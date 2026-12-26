//! Changes the process-wide working directory, so it has a binary to itself.

use futures::executor::block_on;
use winston_file::FileTransport;
use winston_transport::{FormattedEntry, LogInfo, Transport};

#[test]
fn a_bare_filename_rotates_and_recovers_in_the_directory_it_was_opened_in() {
    let dir = std::env::temp_dir().join(format!("winston_file_bare_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();

    let mut transport = FileTransport::builder().filename("app.log").build();
    let rotate = transport.rotate_handle();
    let entry = FormattedEntry::new(LogInfo::new("info", "one"), None);
    block_on(transport.log(entry)).unwrap();

    let orphan = rotate.rotate_and_drain().unwrap().path().to_path_buf();
    let pending = rotate.list_pending_drains();
    std::env::set_current_dir(std::env::temp_dir()).unwrap();
    let pending_elsewhere = rotate.list_pending_drains();
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(pending.unwrap(), std::slice::from_ref(&orphan));
    assert_eq!(pending_elsewhere.unwrap(), [orphan]);
}
