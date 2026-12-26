use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Create `path` with the permissions of the log it holds content from.
///
/// Fails if anything is at `path`, a symlink included: a name that can be
/// predicted must not lead a write out of the log directory.
#[doc(hidden)]
pub fn create_beside(path: &Path, log: &Metadata) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // The umask narrows this. The exact mode follows once the file exists.
        options.mode(log.permissions().mode() & 0o777);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    if let Err(e) = file.set_permissions(log.permissions()) {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    #[cfg(not(unix))]
    let _ = log;
    Ok(file)
}

/// Save the incomplete last line of the log at `path` in `<path>.torn`, or in
/// `<path>.torn.<n>` if that is taken. Saving the same line again changes
/// nothing, so a caller that is interrupted can start over.
#[doc(hidden)]
pub fn set_aside(path: &Path, line: &[u8]) -> io::Result<()> {
    let log = fs::metadata(path)?;
    let mut n = 0u32;
    loop {
        let mut name = path.as_os_str().to_owned();
        name.push(".torn");
        if n > 0 {
            name.push(format!(".{n}"));
        }
        let side = PathBuf::from(name);
        match create_beside(&side, &log) {
            Ok(mut file) => {
                let result = file.write_all(line).and_then(|()| file.sync_all());
                if result.is_err() {
                    let _ = fs::remove_file(&side);
                }
                return result;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let is_file = fs::symlink_metadata(&side).is_ok_and(|m| m.is_file());
                if is_file && fs::read(&side).is_ok_and(|saved| saved == line) {
                    return Ok(());
                }
                n += 1;
            }
            Err(e) => return Err(e),
        }
    }
}
