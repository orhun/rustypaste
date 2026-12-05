use crate::config::Config;
use crate::file::Directory;
use crate::header::ContentDisposition;
use crate::util;
use actix_web::{error, web, Error};
use awc::Client;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{Error as IoError, ErrorKind as IoErrorKind, Result as IoResult, Write};
use std::path::{Path, PathBuf};
use std::str;
use std::sync::RwLock;
use std::{
    convert::{TryFrom, TryInto},
    ops::Add,
};
use url::Url;

/// Type of the data to store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasteType {
    /// Any type of file.
    File,
    /// A file that is on a remote URL.
    RemoteFile,
    /// A file that allowed to be accessed once.
    Oneshot,
    /// A file that only contains an URL.
    Url,
    /// A oneshot url.
    OneshotUrl,
    /// A password-protected file.
    ProtectedFile,
}

/// Slice of all paste variants that may be returned by `/list` endpoint
/// NOTE: PasteType::RemoteFile is missing, because it cannot be distinguished
///       between itself and PasteType::File without storing additional information
pub const PASTE_VARIANTS_LIST: [PasteType; 4] = [
    PasteType::File,
    PasteType::Oneshot,
    PasteType::Url,
    PasteType::OneshotUrl,
];

impl<'a> TryFrom<&'a ContentDisposition> for PasteType {
    type Error = ();
    fn try_from(content_disposition: &'a ContentDisposition) -> Result<Self, Self::Error> {
        if content_disposition.has_form_field("file") {
            Ok(Self::File)
        } else if content_disposition.has_form_field("remote") {
            Ok(Self::RemoteFile)
        } else if content_disposition.has_form_field("oneshot") {
            Ok(Self::Oneshot)
        } else if content_disposition.has_form_field("oneshot_url") {
            Ok(Self::OneshotUrl)
        } else if content_disposition.has_form_field("url") {
            Ok(Self::Url)
        } else if content_disposition.has_form_field("protected") {
            Ok(Self::ProtectedFile)
        } else {
            Err(())
        }
    }
}

impl PasteType {
    /// Returns the corresponding directory of the paste type.
    pub fn get_dir(&self) -> String {
        match self {
            Self::File | Self::RemoteFile => String::new(),
            Self::Oneshot => String::from("oneshot"),
            Self::Url => String::from("url"),
            Self::OneshotUrl => String::from("oneshot_url"),
            Self::ProtectedFile => String::from("protected"),
        }
    }

    /// Returns the given path with [`directory`](Self::get_dir) adjoined.
    pub fn get_path(&self, path: &Path) -> IoResult<PathBuf> {
        let dir = self.get_dir();
        if dir.is_empty() {
            Ok(path.to_path_buf())
        } else {
            util::safe_path_join(path, Path::new(&dir))
        }
    }

    /// Returns `true` if the variant is [`Oneshot`](Self::Oneshot).
    pub fn is_oneshot(&self) -> bool {
        self == &Self::Oneshot
    }

    /// Returns `true` if the variant is [`ProtectedFile`](Self::ProtectedFile).
    pub fn is_protected(&self) -> bool {
        self == &Self::ProtectedFile
    }
}

/// Representation of a single paste.
#[derive(Debug)]
pub struct Paste {
    /// Data to store.
    pub data: Vec<u8>,
    /// Type of the data.
    pub type_: PasteType,
}

/// Result of uploading a file.
#[derive(Debug)]
pub struct UploadResult {
    /// The filename of the uploaded file.
    pub filename: String,
    /// The password for protected files, if applicable.
    ///
    /// This is `Some` only for `PasteType::ProtectedFile`.
    /// All other paste types return `None`.
    pub password: Option<String>,
}

impl Paste {
    /// Writes the bytes to a file in upload directory.
    ///
    /// - If `file_name` does not have an extension, it is replaced with [`default_extension`].
    /// - If `file_name` is "-", it is replaced with "stdin".
    /// - If [`random_url.enabled`] is `true`, `file_name` is replaced with a pet name or random string.
    /// - If `header_filename` is set, it will override the filename.
    ///
    /// [`default_extension`]: crate::config::PasteConfig::default_extension
    /// [`random_url.enabled`]: crate::random::RandomURLConfig::enabled
    pub fn store_file(
        &self,
        file_name: &str,
        expiry_date: Option<u128>,
        header_filename: Option<String>,
        config: &Config,
    ) -> Result<UploadResult, Error> {
        let file_type = infer::get(&self.data);
        if let Some(file_type) = file_type {
            for mime_type in &config.paste.mime_blacklist {
                if mime_type == file_type.mime_type()
                    || (mime_type.ends_with('/') && file_type.mime_type().starts_with(mime_type))
                {
                    return Err(error::ErrorUnsupportedMediaType(
                        "this file type is not permitted",
                    ));
                }
            }
        }

        if let Some(max_dir_size) = config.server.max_upload_dir_size {
            let file_size = u64::try_from(self.data.len()).unwrap_or_default();
            let upload_dir = self.type_.get_path(&config.server.upload_path)?;
            let current_size_of_upload_dir = util::get_dir_size(&upload_dir).map_err(|e| {
                error::ErrorInternalServerError(format!("could not get directory size: {e}"))
            })?;
            let expected_size_of_upload_dir = current_size_of_upload_dir.add(file_size);
            if expected_size_of_upload_dir > max_dir_size {
                return Err(error::ErrorInsufficientStorage(
                    "upload directory size limit exceeded",
                ));
            }
        }

        let mut file_name = match PathBuf::from(file_name)
            .file_name()
            .and_then(|v| v.to_str())
        {
            Some("-") => String::from("stdin"),
            Some(".") => String::from("file"),
            Some(v) => v.to_string(),
            None => String::from("file"),
        };
        if let Some(handle_spaces_config) = config.server.handle_spaces {
            file_name = handle_spaces_config.process_filename(&file_name);
        }

        let base_path =
            util::safe_path_join(self.type_.get_path(&config.server.upload_path)?, &file_name)?;

        let base_extension = match util::get_extension_from_filename(&file_name) {
            Some(ext) => {
                file_name.truncate(file_name.len() - ext.len() - 1);
                ext
            }
            None => file_type
                .map(|t| t.extension())
                .unwrap_or(&config.paste.default_extension)
                .to_string(),
        };
        let base_file_name = file_name;

        let no_extension = config
            .paste
            .random_url
            .as_ref()
            .and_then(|random_url| random_url.no_extension)
            .unwrap_or(false);

        // A caller-supplied filename can only ever collide with itself, and without
        // `random_url` there is no new name to try on the next attempt — retrying only
        // helps when a fresh random name can be generated each time.
        let attempts = match (&config.paste.random_url, &header_filename) {
            (Some(random_url), None) => random_url.retry_count(),
            _ => 1,
        };

        let mut selected = None;
        for _ in 0..attempts {
            let mut file_name = base_file_name.clone();
            let mut extension = base_extension.clone();
            if let Some(random_url) = &config.paste.random_url {
                if let Some(random_text) = random_url.generate() {
                    if let Some(suffix_mode) = random_url.suffix_mode {
                        if suffix_mode {
                            extension = format!("{random_text}.{extension}");
                        } else {
                            file_name = random_text;
                        }
                    } else {
                        file_name = random_text;
                    }
                }
            }
            let mut path = base_path.clone();
            path.set_file_name(file_name);
            if !no_extension {
                path.set_extension(extension);
            }
            if let Some(header_filename) = &header_filename {
                path = util::safe_path_join(
                    self.type_.get_path(&config.server.upload_path)?,
                    header_filename,
                )?;
            }
            let file_name = path
                .file_name()
                .map(|v| v.to_string_lossy())
                .unwrap_or_default()
                .to_string();
            let file_path = util::glob_match_file(path.clone())
                .map_err(|_| IoError::other(String::from("path is not valid")))?;
            if file_path.is_file() && file_path.exists() {
                continue;
            }
            selected = Some((path, file_name));
            break;
        }
        let (mut path, file_name) =
            selected.ok_or_else(|| error::ErrorConflict("file already exists\n"))?;
        if let Some(timestamp) = expiry_date {
            path.set_file_name(format!("{file_name}.{timestamp}"));
        }

        // Generate and store password BEFORE creating content (prevents unprotected window)
        let password = if self.type_.is_protected() {
            let pwd = crate::password::generate_password();
            crate::password::store_password_hash(&path, &pwd)
                .map_err(|e| error::ErrorInternalServerError(format!("password storage: {e}")))?;
            Some(pwd)
        } else {
            None
        };

        // Use `create_new` so a name that a concurrent request wins the race for is
        // never silently overwritten: the exists-check above and this write are still
        // two separate steps, but losing the race now surfaces as a clean 409 instead
        // of a silent overwrite of the other request's content.
        let mut buffer = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == IoErrorKind::AlreadyExists => {
                if self.type_.is_protected() {
                    let _ = crate::password::delete_password_file(&path);
                }
                return Err(error::ErrorConflict("file already exists\n"));
            }
            Err(e) => return Err(e.into()),
        };
        buffer.write_all(&self.data)?;

        Ok(UploadResult {
            filename: file_name,
            password,
        })
    }

    /// Downloads a file from URL and stores it with [`store_file`].
    ///
    /// - File name is inferred from URL if the last URL segment is a file.
    /// - Same content length configuration is applied for download limit.
    /// - Checks SHA256 digest of the downloaded file for preventing duplication.
    /// - Assumes `self.data` contains a valid URL, otherwise returns an error.
    ///
    /// [`store_file`]: Self::store_file
    pub async fn store_remote_file(
        &mut self,
        expiry_date: Option<u128>,
        header_filename: Option<String>,
        client: &Client,
        config: &RwLock<Config>,
    ) -> Result<UploadResult, Error> {
        let data = str::from_utf8(&self.data).map_err(error::ErrorBadRequest)?;
        let url = Url::parse(data).map_err(error::ErrorBadRequest)?;
        let url_clone = url.clone();
        let allow_remote_rfc1918 = config
            .read()
            .map_err(|_| error::ErrorInternalServerError("cannot acquire config"))?
            .paste
            .allow_remote_rfc1918
            .unwrap_or(false);
        match web::block(move || util::validate_remote_url(&url_clone, allow_remote_rfc1918)).await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                warn!("URL validation failed for {}: {}", url, e);
                return Err(error::ErrorBadRequest("invalid remote URL\n"));
            }
            Err(e) => return Err(error::ErrorInternalServerError(e.to_string())),
        }
        let file_name = url
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .filter(|&name| !name.is_empty())
            .unwrap_or("file");
        let mut response = client
            .get(url.as_str())
            .send()
            .await
            .map_err(error::ErrorInternalServerError)?;
        let payload_limit = config
            .read()
            .map_err(|_| error::ErrorInternalServerError("cannot acquire config"))?
            .server
            .max_content_length
            .try_into()
            .map_err(error::ErrorInternalServerError)?;
        let bytes = response
            .body()
            .limit(payload_limit)
            .await
            .map_err(error::ErrorInternalServerError)?
            .to_vec();
        let config = config
            .read()
            .map_err(|_| error::ErrorInternalServerError("cannot acquire config"))?;
        let bytes_checksum = util::sha256_digest(&*bytes)?;
        self.data = bytes;
        if !config.paste.duplicate_files.unwrap_or(true) && expiry_date.is_none() {
            if let Some(file) =
                Directory::try_from(config.server.upload_path.as_path())?.get_file(bytes_checksum)
            {
                return Ok(UploadResult {
                    filename: file
                        .path
                        .file_name()
                        .map(|v| v.to_string_lossy())
                        .unwrap_or_default()
                        .to_string(),
                    password: None,
                });
            }
        }
        self.store_file(file_name, expiry_date, header_filename, &config)
    }

    /// Writes an URL to a file in upload directory.
    ///
    /// - Checks if the data is a valid URL.
    /// - If [`random_url.enabled`] is `true`, file name is set to a pet name or random string.
    ///
    /// [`random_url.enabled`]: crate::random::RandomURLConfig::enabled
    #[allow(deprecated)]
    pub fn store_url(
        &self,
        expiry_date: Option<u128>,
        header_filename: Option<String>,
        config: &Config,
    ) -> Result<UploadResult, Error> {
        let data = str::from_utf8(&self.data).map_err(error::ErrorBadRequest)?;
        let url = Url::parse(data).map_err(error::ErrorBadRequest)?;
        let mut file_name = self.type_.get_dir();
        if let Some(random_url) = &config.paste.random_url {
            if let Some(random_text) = random_url.generate() {
                file_name = random_text;
            }
        }
        if let Some(header_filename) = header_filename {
            file_name = header_filename;
        }
        let mut path =
            util::safe_path_join(self.type_.get_path(&config.server.upload_path)?, &file_name)?;
        let alt_path = util::glob_match_file(path.clone())
            .map_err(|_| IoError::other(String::from("path is not valid")))?;
        if alt_path.exists() {
            return Err(error::ErrorConflict("file already exists\n"));
        }
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| IoError::new(IoErrorKind::InvalidInput, "filename is empty"))?;
        if let Some(timestamp) = expiry_date {
            path.set_file_name(format!("{file_name}.{timestamp}"));
        }
        fs::write(&path, url.to_string())?;
        Ok(UploadResult {
            filename: file_name,
            password: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random::{RandomURLConfig, RandomURLType};
    use crate::util;
    use actix_web::web::Data;
    use awc::ClientBuilder;
    use byte_unit::Byte;
    use std::env;
    use std::str::FromStr;
    use std::time::Duration;

    #[actix_rt::test]
    #[allow(deprecated)]
    async fn test_paste_data() -> Result<(), Error> {
        let mut config = Config::default();
        config.server.upload_path = env::current_dir()?;
        config.paste.random_url = Some(RandomURLConfig {
            enabled: Some(true),
            words: Some(3),
            separator: Some(String::from("_")),
            type_: RandomURLType::PetName,
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![65, 66, 67],
            type_: PasteType::File,
        };
        let result = paste.store_file("test.txt", None, None, &config)?;
        assert_eq!("ABC", fs::read_to_string(&result.filename)?);
        assert_eq!(
            Some("txt"),
            PathBuf::from(&result.filename)
                .extension()
                .and_then(|v| v.to_str())
        );
        fs::remove_file(result.filename)?;

        config.paste.random_url = Some(RandomURLConfig {
            length: Some(4),
            type_: RandomURLType::Alphanumeric,
            suffix_mode: Some(true),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![116, 101, 115, 115, 117, 115],
            type_: PasteType::File,
        };
        let result = paste.store_file("foo.tar.gz", None, None, &config)?;
        assert_eq!("tessus", fs::read_to_string(&result.filename)?);
        assert!(result.filename.ends_with(".tar.gz"));
        assert!(result.filename.starts_with("foo."));
        fs::remove_file(result.filename)?;

        config.paste.random_url = Some(RandomURLConfig {
            length: Some(4),
            type_: RandomURLType::Alphanumeric,
            suffix_mode: Some(true),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![116, 101, 115, 115, 117, 115],
            type_: PasteType::File,
        };
        let result = paste.store_file(".foo.tar.gz", None, None, &config)?;
        assert_eq!("tessus", fs::read_to_string(&result.filename)?);
        assert!(result.filename.ends_with(".tar.gz"));
        assert!(result.filename.starts_with(".foo."));
        fs::remove_file(result.filename)?;

        config.paste.random_url = Some(RandomURLConfig {
            length: Some(4),
            type_: RandomURLType::Alphanumeric,
            suffix_mode: Some(false),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![116, 101, 115, 115, 117, 115],
            type_: PasteType::File,
        };
        let result = paste.store_file("foo.tar.gz", None, None, &config)?;
        assert_eq!("tessus", fs::read_to_string(&result.filename)?);
        assert!(result.filename.ends_with(".tar.gz"));
        fs::remove_file(result.filename)?;

        config.paste.default_extension = String::from("txt");
        config.paste.random_url = None;
        let paste = Paste {
            data: vec![120, 121, 122],
            type_: PasteType::File,
        };
        let result = paste.store_file(".foo", None, None, &config)?;
        assert_eq!("xyz", fs::read_to_string(&result.filename)?);
        assert_eq!(".foo.txt", result.filename);
        fs::remove_file(result.filename)?;

        config.paste.default_extension = String::from("bin");
        config.paste.random_url = Some(RandomURLConfig {
            length: Some(10),
            type_: RandomURLType::Alphanumeric,
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![120, 121, 122],
            type_: PasteType::File,
        };
        let result = paste.store_file("random", None, None, &config)?;
        assert_eq!("xyz", fs::read_to_string(&result.filename)?);
        assert_eq!(
            Some("bin"),
            PathBuf::from(&result.filename)
                .extension()
                .and_then(|v| v.to_str())
        );
        fs::remove_file(result.filename)?;

        config.paste.random_url = Some(RandomURLConfig {
            length: Some(4),
            type_: RandomURLType::Alphanumeric,
            suffix_mode: Some(true),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![116, 101, 115, 115, 117, 115],
            type_: PasteType::File,
        };
        let result = paste.store_file(
            "filename.txt",
            None,
            Some("fn_from_header.txt".to_string()),
            &config,
        )?;
        assert_eq!("tessus", fs::read_to_string(&result.filename)?);
        assert_eq!("fn_from_header.txt", result.filename);
        fs::remove_file(result.filename)?;

        config.paste.random_url = Some(RandomURLConfig {
            length: Some(4),
            type_: RandomURLType::Alphanumeric,
            suffix_mode: Some(true),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![116, 101, 115, 115, 117, 115],
            type_: PasteType::File,
        };
        let result = paste.store_file(
            "filename.txt",
            None,
            Some("fn_from_header".to_string()),
            &config,
        )?;
        assert_eq!("tessus", fs::read_to_string(&result.filename)?);
        assert_eq!("fn_from_header", result.filename);
        fs::remove_file(result.filename)?;

        config.paste.random_url = Some(RandomURLConfig {
            length: Some(8),
            type_: RandomURLType::Alphanumeric,
            no_extension: Some(true),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![116, 101, 115, 115, 117, 115],
            type_: PasteType::File,
        };
        let result = paste.store_file("filename.txt", None, None, &config)?;
        assert_eq!("tessus", fs::read_to_string(&result.filename)?);
        assert_eq!(8, result.filename.len());
        fs::remove_file(result.filename)?;

        for paste_type in &[PasteType::Url, PasteType::Oneshot] {
            fs::create_dir_all(
                paste_type
                    .get_path(&config.server.upload_path)
                    .expect("Bad upload path"),
            )?;
        }

        config.paste.random_url = None;
        let paste = Paste {
            data: vec![116, 101, 115, 116],
            type_: PasteType::Oneshot,
        };
        let expiry_date = util::get_system_time()?.as_millis() + 100;
        let result = paste.store_file("test.file", Some(expiry_date), None, &config)?;
        let file_path = PasteType::Oneshot
            .get_path(&config.server.upload_path)
            .expect("Bad upload path")
            .join(format!("{}.{expiry_date}", result.filename));
        assert_eq!("test", fs::read_to_string(&file_path)?);
        fs::remove_file(file_path)?;

        config.paste.random_url = Some(RandomURLConfig {
            enabled: Some(true),
            ..RandomURLConfig::default()
        });
        let url = String::from("https://orhun.dev/");
        let paste = Paste {
            data: url.as_bytes().to_vec(),
            type_: PasteType::Url,
        };
        let result = paste.store_url(None, None, &config)?;
        let file_path = PasteType::Url
            .get_path(&config.server.upload_path)
            .expect("Bad upload path")
            .join(&result.filename);
        assert_eq!(url, fs::read_to_string(&file_path)?);
        fs::remove_file(file_path)?;

        let url = String::from("testurl.com");
        let paste = Paste {
            data: url.as_bytes().to_vec(),
            type_: PasteType::Url,
        };
        assert!(paste.store_url(None, None, &config).is_err());

        let url = String::from("https://orhun.dev/");
        let paste = Paste {
            data: url.as_bytes().to_vec(),
            type_: PasteType::Url,
        };
        let result = paste.store_url(None, Some("prepared-name".to_string()), &config)?;
        let file_path = PasteType::Url
            .get_path(&config.server.upload_path)
            .expect("Bad upload path")
            .join(&result.filename);
        assert_eq!(result.filename, "prepared-name");
        assert_eq!(url, fs::read_to_string(&file_path)?);
        fs::remove_file(file_path)?;

        config.server.max_content_length = Byte::from_str("30k").expect("cannot parse byte");
        let url = String::from(
            "https://raw.githubusercontent.com/orhun/rustypaste/refs/heads/master/img/rp_test_3b5eeeee7a7326cd6141f54820e6356a0e9d1dd4021407cb1d5e9de9f034ed2f.png",
        );
        let mut paste = Paste {
            data: url.as_bytes().to_vec(),
            type_: PasteType::RemoteFile,
        };
        let client_data = Data::new(
            ClientBuilder::new()
                .timeout(Duration::from_secs(30))
                .finish(),
        );
        let result = paste
            .store_remote_file(None, None, &client_data, &RwLock::new(config.clone()))
            .await?;
        let file_path = PasteType::RemoteFile
            .get_path(&config.server.upload_path)
            .expect("Bad upload path")
            .join(result.filename);
        assert_eq!(
            "3b5eeeee7a7326cd6141f54820e6356a0e9d1dd4021407cb1d5e9de9f034ed2f",
            util::sha256_digest(&*paste.data)?
        );
        fs::remove_file(file_path)?;

        config.server.max_content_length = Byte::from_str("30k").expect("cannot parse byte");
        let url = String::from(
            "https://raw.githubusercontent.com/orhun/rustypaste/refs/heads/master/img/rp_test_3b5eeeee7a7326cd6141f54820e6356a0e9d1dd4021407cb1d5e9de9f034ed2f.png",
        );
        let mut paste = Paste {
            data: url.as_bytes().to_vec(),
            type_: PasteType::RemoteFile,
        };
        let client_data = Data::new(
            ClientBuilder::new()
                .timeout(Duration::from_secs(30))
                .finish(),
        );
        let result = paste
            .store_remote_file(
                None,
                Some("fn_from_header.txt".to_string()),
                &client_data,
                &RwLock::new(config.clone()),
            )
            .await?;
        assert_eq!("fn_from_header.txt", result.filename);
        let file_path = PasteType::RemoteFile
            .get_path(&config.server.upload_path)
            .expect("Bad upload path")
            .join(result.filename);
        assert_eq!(
            "3b5eeeee7a7326cd6141f54820e6356a0e9d1dd4021407cb1d5e9de9f034ed2f",
            util::sha256_digest(&*paste.data)?
        );
        fs::remove_file(file_path)?;

        for paste_type in &[PasteType::Url, PasteType::Oneshot] {
            fs::remove_dir(
                paste_type
                    .get_path(&config.server.upload_path)
                    .expect("Bad upload path"),
            )?;
        }

        Ok(())
    }

    /// Alphabet used by [`RandomURLType::Alphanumeric`], in the same order `rand`'s
    /// `Alphanumeric` distribution draws from. Used to pre-create every possible
    /// single-character name so collisions are deterministic in tests below.
    const ALPHANUMERIC_CHARS: &str =
        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

    #[actix_rt::test]
    async fn test_random_url_retry_on_collision() -> Result<(), Error> {
        let dir = env::current_dir()?.join("test_random_url_retry_on_collision");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;

        // occupy every possible name except the last one
        let (taken, free) = ALPHANUMERIC_CHARS.split_at(ALPHANUMERIC_CHARS.len() - 1);
        for c in taken.chars() {
            fs::write(dir.join(format!("{c}.txt")), "occupied")?;
        }

        let mut config = Config::default();
        config.server.upload_path = dir.clone();
        config.paste.default_extension = String::from("txt");
        config.paste.random_url = Some(RandomURLConfig {
            length: Some(1),
            type_: RandomURLType::Alphanumeric,
            retry_count: Some(1000),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![120, 121, 122],
            type_: PasteType::File,
        };
        let result = paste.store_file("upload.txt", None, None, &config)?;
        assert_eq!(format!("{free}.txt"), result.filename);
        assert_eq!("xyz", fs::read_to_string(dir.join(&result.filename))?);

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[actix_rt::test]
    async fn test_random_url_retry_exhausted() -> Result<(), Error> {
        let dir = env::current_dir()?.join("test_random_url_retry_exhausted");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;

        // occupy every possible name
        for c in ALPHANUMERIC_CHARS.chars() {
            fs::write(dir.join(format!("{c}.txt")), "occupied")?;
        }

        let mut config = Config::default();
        config.server.upload_path = dir.clone();
        config.paste.default_extension = String::from("txt");
        config.paste.random_url = Some(RandomURLConfig {
            length: Some(1),
            type_: RandomURLType::Alphanumeric,
            retry_count: Some(5),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![120, 121, 122],
            type_: PasteType::File,
        };
        let error = paste
            .store_file("upload.txt", None, None, &config)
            .expect_err("random name should have been exhausted");
        assert_eq!(409, error.error_response().status());

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[actix_rt::test]
    async fn test_random_url_header_filename_not_retried() -> Result<(), Error> {
        let dir = env::current_dir()?.join("test_random_url_header_filename_not_retried");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("taken.txt"), "occupied")?;

        let mut config = Config::default();
        config.server.upload_path = dir.clone();
        config.paste.default_extension = String::from("txt");
        config.paste.random_url = Some(RandomURLConfig {
            length: Some(1),
            type_: RandomURLType::Alphanumeric,
            retry_count: Some(1000),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![120, 121, 122],
            type_: PasteType::File,
        };
        // a header filename is deterministic (not random), so a collision must fail
        // immediately rather than retrying
        let error = paste
            .store_file("upload.txt", None, Some("taken.txt".to_string()), &config)
            .expect_err("header filename collision should not be retried");
        assert_eq!(409, error.error_response().status());

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[actix_rt::test]
    async fn test_random_url_suffix_mode_not_compounded_across_retries() -> Result<(), Error> {
        let dir =
            env::current_dir()?.join("test_random_url_suffix_mode_not_compounded_across_retries");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;

        // occupy every possible name except the last one, so several retries are
        // needed almost certainly
        let (taken, _free) = ALPHANUMERIC_CHARS.split_at(ALPHANUMERIC_CHARS.len() - 1);
        for c in taken.chars() {
            fs::write(dir.join(format!("foo.{c}.txt")), "occupied")?;
        }

        let mut config = Config::default();
        config.server.upload_path = dir.clone();
        config.paste.default_extension = String::from("txt");
        config.paste.random_url = Some(RandomURLConfig {
            length: Some(1),
            type_: RandomURLType::Alphanumeric,
            suffix_mode: Some(true),
            retry_count: Some(1000),
            ..RandomURLConfig::default()
        });
        let paste = Paste {
            data: vec![120, 121, 122],
            type_: PasteType::File,
        };
        let result = paste.store_file("foo.txt", None, None, &config)?;
        // exactly "foo.<random>.txt" - the extension must not accumulate an extra
        // random segment on every retry
        assert_eq!(2, result.filename.matches('.').count());
        assert!(result.filename.starts_with("foo."));
        assert!(result.filename.ends_with(".txt"));

        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
