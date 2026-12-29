//! Secrets on their way to a program: checked, written to private files where
//! the program wants a file, and listed for masking its output.
//!
//! A secret delivered as a file is `<state dir>/secrets/<NAME>`. The state
//! directory is closed to `fs/*`, so only programs read it.
//! The path of a name never changes, and the file is replaced as a whole, so
//! a running program sees the old content or the new one. A file that is
//! right already is left alone. The files stay between commands, because
//! programs outlive the request that started them; the next request that
//! names all secret files removes the others.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use environment_protocol::{
    bytes::{SecretString, encode_hex},
    data::secret::{SecretDelivery, SecretVariable, is_windows_device},
    error::{Capability, ProtocolError},
};

use crate::filesystem::Directory;

/// Below the state directory.
const DIRECTORY: &str = "secrets";

/// Secrets ready for a start.
#[derive(Default)]
pub(crate) struct DeliveredSecrets {
    /// What each variable holds: the secret, or the path of its file.
    pub env: BTreeMap<String, SecretString>,
    /// What the output must not show, longest first.
    pub redactions: Vec<Vec<u8>>,
}

/// Check the `secretEnv` and `secretFiles` of a request before anything runs.
/// `field` is the wire path of the object that carries them, with a final
/// dot unless it is the request itself. Names are checked by the caller.
pub(crate) fn validate(
    secrets: &BTreeMap<String, SecretVariable>,
    secret_files: Option<&[String]>,
    field: &str,
) -> Result<(), ProtocolError> {
    let env_field = format!("{field}secretEnv");
    let files_field = format!("{field}secretFiles");
    let mut files: Vec<&String> = secret_files.unwrap_or_default().iter().collect();
    for name in &files {
        validate_file_name(name, &files_field)?;
    }
    for (name, secret) in secrets {
        match secret.delivery {
            SecretDelivery::File | SecretDelivery::PlainFile => {
                validate_file_name(name, &env_field)?;
                if let Err(error) = secret.bytes() {
                    return Err(ProtocolError::invalid_field(
                        env_field,
                        format!("{name}: {error}"),
                    ));
                }
                if secret_files.is_some_and(|files| !files.contains(name)) {
                    return Err(ProtocolError::invalid_field(
                        files_field,
                        format!("{name} is delivered as a file and not listed"),
                    ));
                }
                if secret_files.is_none() {
                    files.push(name);
                }
                continue;
            }
            SecretDelivery::Hidden => return Err(cannot_hide(name)),
            SecretDelivery::Value => {}
        }
        if secret.encoding.is_some() {
            return Err(ProtocolError::invalid_field(
                env_field,
                format!("{name} is encoded and can only be delivered as a file"),
            ));
        }
        if secret.value.expose().contains('\0') {
            return Err(ProtocolError::invalid_field(
                env_field,
                format!("value of {name} contains NUL"),
            ));
        }
    }
    // Two names that differ only in case would share one file there.
    if cfg!(any(windows, target_os = "macos")) {
        for (index, name) in files.iter().enumerate() {
            if let Some(other) = files[..index]
                .iter()
                .find(|other| *other != name && other.eq_ignore_ascii_case(name))
            {
                return Err(ProtocolError::invalid_field(
                    files_field,
                    format!("{other} and {name} differ only in upper and lower case"),
                ));
            }
        }
    }
    Ok(())
}

/// Programs run as the daemon's own user, so it cannot keep anything from
/// them. Such a secret is never delivered in the open instead.
fn cannot_hide(name: &str) -> ProtocolError {
    ProtocolError::capability_unavailable(
        Capability::SecretHidden,
        format!("this daemon cannot hide the secret {name} from programs"),
    )
}

/// The name of a secret file is the name of its variable, so it must be a
/// plain identifier: no separator, no dot, no name with a meaning of its own.
fn validate_file_name(name: &str, field: &str) -> Result<(), ProtocolError> {
    let identifier = (1..=128).contains(&name.len())
        && !name.starts_with(|first: char| first.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if !identifier || (cfg!(windows) && is_windows_device(name)) {
        return Err(ProtocolError::invalid_field(
            field,
            format!(
                "{name:?} cannot name a secret file; use letters, digits and underscores, \
                 and no digit first"
            ),
        ));
    }
    Ok(())
}

/// What masking looks for: every secret as it was sent and, for one that
/// encodes text, that text. Without its final line breaks, because shells
/// drop them.
fn redactions<'a>(secrets: impl Iterator<Item = &'a SecretVariable>) -> Vec<Vec<u8>> {
    let mut redactions = Vec::new();
    for secret in secrets {
        if secret.delivery == SecretDelivery::PlainFile {
            continue;
        }
        redactions.push(without_line_breaks(secret.value.expose()));
        if secret.encoding.is_some()
            && let Ok(decoded) = secret.bytes()
            && let Ok(text) = std::str::from_utf8(&decoded)
        {
            redactions.push(without_line_breaks(text));
        }
    }
    redactions.retain(|secret| !secret.is_empty());
    // A secret inside another one must not split it before it is found.
    redactions.sort_by(|left, right| right.len().cmp(&left.len()).then(left.cmp(right)));
    redactions.dedup();
    redactions
}

fn without_line_breaks(text: &str) -> Vec<u8> {
    text.trim_end_matches(['\r', '\n']).as_bytes().to_vec()
}

/// The content of a secret file. Text gets the final line break that some
/// programs insist on, such as SSH for a key.
fn file_content(secret: &SecretVariable) -> Result<Vec<u8>, String> {
    let mut content = secret
        .bytes()
        .map_err(|error| error.to_string())?
        .into_owned();
    if secret.encoding.is_none() && content.last() != Some(&b'\n') {
        content.push(b'\n');
    }
    Ok(content)
}

/// The secret files of this daemon.
pub(crate) struct SecretFiles {
    directory: PathBuf,
    /// One start at a time compares, writes and removes.
    writing: Mutex<()>,
}

impl SecretFiles {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            directory: state_dir.join(DIRECTORY),
            writing: Mutex::new(()),
        }
    }

    /// Remove every file that `names` does not list. A file that cannot be
    /// removed is reported and tried again by the next request.
    pub fn retain(&self, names: &[String]) {
        let _writing = self
            .writing
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // Open the child without following links and keep that directory
        // open for removal, even if a program replaces it during cleanup.
        let state_dir = self.directory.parent().expect("secrets below state");
        let listed = Directory::open_host(state_dir).and_then(|state| {
            let directory = state.child(DIRECTORY.as_ref())?;
            let entries = directory.names()?;
            Ok((directory, entries))
        });
        let (directory, entries) = match listed {
            Ok(listed) => listed,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                eprintln!("lightspeed-envd: could not list the secret files: {error}");
                return;
            }
        };
        for name in entries {
            if names.iter().any(|kept| name == kept.as_str()) {
                continue;
            }
            if let Err(error) = directory.remove_tree(&name)
                && error.kind() != io::ErrorKind::NotFound
            {
                eprintln!(
                    "lightspeed-envd: could not remove the secret file {}: {error}",
                    name.display()
                );
            }
        }
    }

    /// Write what a program gets as a file, and say what its variables hold.
    /// The secrets passed [`validate`].
    pub fn deliver(
        &self,
        secrets: BTreeMap<String, SecretVariable>,
    ) -> Result<DeliveredSecrets, ProtocolError> {
        let redactions = redactions(secrets.values());
        let mut env = BTreeMap::new();
        for (name, secret) in secrets {
            let value = match secret.delivery {
                SecretDelivery::File | SecretDelivery::PlainFile => {
                    self.write(&name, &secret).map_err(|error| {
                        ProtocolError::process_failed(format!(
                            "could not write the secret file of {name}: {error}"
                        ))
                    })?
                }
                SecretDelivery::Value => secret.value,
                SecretDelivery::Hidden => return Err(cannot_hide(&name)),
            };
            env.insert(name, value);
        }
        Ok(DeliveredSecrets { env, redactions })
    }

    /// Make the file of `name` hold the secret and return its path.
    fn write(&self, name: &str, secret: &SecretVariable) -> Result<SecretString, String> {
        let content = file_content(secret)?;
        let path = self.directory.join(name);
        let value = path
            .to_str()
            .ok_or("the state directory is not UTF-8")?
            .to_owned();
        let _writing = self
            .writing
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !holds(&path, &content) {
            self.replace(name, &path, &content)
                .map_err(|error| error.to_string())?;
        }
        Ok(SecretString::new(value))
    }

    fn replace(&self, name: &str, path: &Path, content: &[u8]) -> io::Result<()> {
        prepare_directory(&self.directory)?;
        let mut suffix = [0u8; 8];
        rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut suffix)
            .map_err(io::Error::other)?;
        // No variable starts with a dot, so `retain` also clears what a
        // daemon that died here left behind.
        let temporary = self
            .directory
            .join(format!(".{name}.{}", encode_hex(&suffix)));
        let written = write_private(&temporary, content).and_then(|()| {
            // A directory in the place of the file, which only a program can
            // have made, would block the rename for good.
            if fs::symlink_metadata(path).is_ok_and(|found| found.is_dir()) {
                fs::remove_dir_all(path)?;
            }
            fs::rename(&temporary, path)
        });
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
    }
}

/// Create the directory for the account of this daemon only, or restrict the
/// one there is. Programs run as the same user, so anything may be in its
/// place.
#[cfg(not(windows))]
fn prepare_directory(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    match fs::symlink_metadata(directory) {
        Ok(found) if found.is_dir() => {
            if found.permissions().mode() & 0o777 == 0o700 {
                return Ok(());
            }
            return fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
        }
        Ok(_) => fs::remove_file(directory)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::DirBuilder::new().mode(0o700).create(directory)
}

#[cfg(windows)]
fn prepare_directory(directory: &Path) -> io::Result<()> {
    crate::windows_security::prepare_private_directory(directory)
}

fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    #[cfg(not(windows))]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
    };
    #[cfg(windows)]
    let mut file = crate::windows_security::create_private_file(path)?;
    file.write_all(content)
}

/// Whether `path` is a private regular file with exactly this content.
fn holds(path: &Path, content: &[u8]) -> bool {
    let Ok(found) = fs::symlink_metadata(path) else {
        return false;
    };
    if !found.is_file() || found.len() != content.len() as u64 {
        return false;
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        found.permissions().mode() & 0o777 == 0o600
            && found.nlink() == 1
            && fs::read(path).is_ok_and(|current| current == content)
    }
    #[cfg(windows)]
    {
        use std::io::Read as _;
        // Opening restricts the file to this account again.
        let mut current = Vec::with_capacity(content.len());
        crate::windows_security::open_private_file(path)
            .and_then(|mut file| file.read_to_end(&mut current))
            .is_ok_and(|_| current == content)
    }
}

#[cfg(test)]
mod tests {
    use environment_protocol::{
        data::secret::SecretEncoding,
        error::{ErrorData, ProtocolErrorKind},
    };

    use super::*;

    fn file(value: &str) -> SecretVariable {
        SecretVariable {
            delivery: SecretDelivery::File,
            ..SecretVariable::value(value)
        }
    }

    fn encoded(value: &str) -> SecretVariable {
        SecretVariable {
            encoding: Some(SecretEncoding::Base64),
            ..file(value)
        }
    }

    fn one(name: &str, secret: SecretVariable) -> BTreeMap<String, SecretVariable> {
        BTreeMap::from([(name.to_owned(), secret)])
    }

    /// A state directory and its secret files.
    fn files() -> (tempfile::TempDir, SecretFiles) {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().canonicalize().unwrap();
        #[cfg(windows)]
        let state = crate::windows_security::local_drive_path(&state).unwrap();
        (temp, SecretFiles::new(&state))
    }

    /// Deliver one file and return its path.
    fn write(files: &SecretFiles, name: &str, secret: SecretVariable) -> PathBuf {
        let delivered = files.deliver(one(name, secret)).unwrap();
        PathBuf::from(delivered.env[name].expose())
    }

    fn names(files: &SecretFiles) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(&files.directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_file_holds_the_secret_with_one_final_line_break() {
        let (_temp, files) = files();
        for (secret, content) in [
            (file("key"), &b"key\n"[..]),
            (file("key\n"), b"key\n"),
            (file("a\nb\n\n"), b"a\nb\n\n"),
            (file(""), b"\n"),
            (encoded("a2V5"), b"key"),
            (encoded("AP8KDQ=="), b"\x00\xff\n\r"),
        ] {
            let path = write(&files, "KEY", secret);
            assert_eq!(path, files.directory.join("KEY"));
            assert_eq!(fs::read(&path).unwrap(), content);
        }
        assert_eq!(names(&files), ["KEY"], "no temporary file is left behind");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_the_file_and_a_right_one_is_left_alone() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let (_temp, files) = files();
        let path = write(&files, "KEY", file("one"));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&files.directory), 0o700);

        let inode = |path: &Path| fs::metadata(path).unwrap().ino();
        let first = inode(&path);
        let mut open = fs::File::open(&path).unwrap();
        write(&files, "KEY", file("one"));
        assert_eq!(inode(&path), first, "the same content is not written again");
        write(&files, "KEY", file("two"));
        assert_ne!(inode(&path), first, "the file is replaced as a whole");
        let mut before = String::new();
        io::Read::read_to_string(&mut open, &mut before).unwrap();
        assert_eq!(before, "one\n", "a reader keeps the content it opened");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write(&files, "KEY", file("two"));
        assert_eq!(mode(&path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn what_a_program_put_in_the_way_is_replaced() {
        let (temp, files) = files();
        let elsewhere = temp.path().join("elsewhere");
        fs::write(&elsewhere, "one\n").unwrap();
        let path = write(&files, "KEY", file("one"));

        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        write(&files, "KEY", file("one"));
        assert!(!fs::symlink_metadata(&path).unwrap().is_symlink());

        fs::remove_file(&path).unwrap();
        fs::create_dir_all(path.join("nested")).unwrap();
        write(&files, "KEY", file("two"));
        assert_eq!(fs::read(&path).unwrap(), b"two\n");
        assert_eq!(fs::read(&elsewhere).unwrap(), b"one\n");

        fs::remove_dir_all(&files.directory).unwrap();
        std::os::unix::fs::symlink(temp.path(), &files.directory).unwrap();
        write(&files, "KEY", file("two"));
        assert!(!temp.path().join("KEY").exists());
        assert_eq!(fs::read(&path).unwrap(), b"two\n");
    }

    #[test]
    fn cleanup_does_not_follow_a_link_in_place_of_the_secrets_directory() {
        let (_temp, files) = files();
        let elsewhere = tempfile::tempdir().unwrap();
        let saved = elsewhere.path().join("KEY");
        fs::write(&saved, b"keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(elsewhere.path(), &files.directory).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(elsewhere.path(), &files.directory)
            .expect("this test requires symbolic-link creation privilege or Developer Mode");

        files.retain(&[]);
        assert_eq!(fs::read(saved).unwrap(), b"keep");
    }

    #[test]
    fn files_that_are_no_longer_named_are_removed() {
        let (_temp, files) = files();
        files.retain(&["KEY".to_owned()]);
        for name in ["KEY", "OTHER", "THIRD"] {
            write(&files, name, file(name));
        }
        fs::write(files.directory.join(".KEY.0011"), "left by a crash").unwrap();
        files.retain(&["OTHER".to_owned(), "UNUSED".to_owned()]);
        assert_eq!(names(&files), ["OTHER"]);
        files.retain(&[]);
        assert!(names(&files).is_empty());
    }

    #[test]
    fn concurrent_starts_always_leave_one_whole_secret() {
        let (_temp, files) = files();
        let long = |digit: usize| digit.to_string().repeat(100_000);
        std::thread::scope(|scope| {
            for digit in 0..4 {
                let files = &files;
                scope.spawn(move || {
                    for _ in 0..20 {
                        let path = write(files, "SHARED", file(&long(digit)));
                        let content = fs::read_to_string(path).unwrap();
                        assert_eq!(content.len(), 100_001);
                        let first = content.as_bytes()[0];
                        assert!(content.trim_end().bytes().all(|byte| byte == first));
                        let own = write(files, &format!("OWN_{digit}"), file(&long(digit)));
                        assert_eq!(fs::read_to_string(own).unwrap().trim_end(), long(digit));
                    }
                });
            }
        });
        assert_eq!(
            names(&files),
            ["OWN_0", "OWN_1", "OWN_2", "OWN_3", "SHARED"]
        );
    }

    #[test]
    fn a_failed_write_names_the_variable_and_not_the_value() {
        let temp = tempfile::tempdir().unwrap();
        let blocked = temp.path().join("blocked");
        fs::write(&blocked, b"").unwrap();
        let error = SecretFiles::new(&blocked)
            .deliver(one("SSH_KEY", file("hunter2")))
            .err()
            .expect("no directory can be made below a file");
        assert_eq!(error.kind(), ProtocolErrorKind::ProcessFailed);
        assert!(error.message.contains("SSH_KEY"), "{error}");
        assert!(!error.message.contains("hunter2"), "{error}");
    }

    #[test]
    fn what_cannot_be_delivered_is_refused_before_anything_runs() {
        let check = |name: &str, secret, files: Option<&[String]>| {
            validate(&one(name, secret), files, "command.").map_err(|error| error.data)
        };
        let invalid = |field: &str| {
            Err(ErrorData::InvalidParams {
                field: Some(format!("command.{field}")),
                ceiling: None,
            })
        };
        assert_eq!(check("KEY", file("x"), None), Ok(()));
        let listed = ["KEY".to_owned()];
        assert_eq!(check("KEY", file("x"), Some(&listed)), Ok(()));
        assert_eq!(
            check("NEW", file("x"), Some(&listed)),
            invalid("secretFiles")
        );
        assert_eq!(
            check("NEW", SecretVariable::value("x"), Some(&listed)),
            Ok(()),
            "the list only names files"
        );

        let mut hidden = SecretVariable::value("x");
        hidden.delivery = SecretDelivery::Hidden;
        assert_eq!(
            check("KEY", hidden.clone(), None),
            Err(ErrorData::CapabilityUnavailable {
                capability: Capability::SecretHidden
            })
        );
        let (_temp, files) = files();
        assert!(files.deliver(one("KEY", hidden)).is_err());

        let mut as_value = encoded("a2V5");
        as_value.delivery = SecretDelivery::Value;
        assert_eq!(check("KEY", as_value, None), invalid("secretEnv"));
        assert_eq!(
            check("KEY", encoded("not base64"), None),
            invalid("secretEnv")
        );
        assert_eq!(
            check("KEY", SecretVariable::value("a\0b"), None),
            invalid("secretEnv")
        );

        for name in [
            "", ".", "..", "../x", "a/b", "a\\b", ".KEY", "A-B", "1A", "a b",
        ] {
            assert_eq!(check(name, file("x"), None), invalid("secretEnv"), "{name}");
            assert_eq!(
                validate(&BTreeMap::new(), Some(&[name.to_owned()]), "command.")
                    .map_err(|error| error.data),
                invalid("secretFiles"),
                "{name}"
            );
        }
        assert!(is_windows_device("nul") && is_windows_device("COM1"));
        assert!(!is_windows_device("COM") && !is_windows_device("NULL"));
        if cfg!(any(windows, target_os = "macos")) {
            let names = ["KEY".to_owned(), "Key".to_owned()];
            assert!(validate(&BTreeMap::new(), Some(&names), "").is_err());
        }
    }

    #[test]
    fn output_is_masked_for_every_way_of_delivery() {
        let redactions = redactions(
            [
                SecretVariable::value("token"),
                file("token-with-more\n"),
                encoded("c3dvcmRmaXNoCg=="),
                encoded("AP8KDQ=="),
                file("\n"),
            ]
            .iter(),
        );
        let expected: [&[u8]; 5] = [
            b"c3dvcmRmaXNoCg==",
            b"token-with-more",
            b"swordfish",
            b"AP8KDQ==",
            b"token",
        ];
        assert_eq!(redactions, expected);
    }
}
