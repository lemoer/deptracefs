use crate::lower::factory::init_fs;
use std::io::{Read, Seek};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::{assert_matches, io, path};
use std::path::Path;
use tempfile;
use std::panic::{
    catch_unwind, resume_unwind, AssertUnwindSafe,
};

fn with_test_fs(test: impl FnOnce(&Path, &Path, &Path)) {
    let debug = std::env::var_os("DEBUG_FUSE").is_some();

    let lower = tempfile::tempdir().unwrap();
    let mount = tempfile::tempdir().unwrap();

    let lower_path_str = lower.path().to_str().unwrap();
    let mount_path_str = mount.path().to_str().unwrap();

    let fs
        = init_fs(
            lower_path_str,
            vec!["a", "b"],
            1, false);

    
    eprintln!("Lower: {}", lower.path().display());
    eprintln!("Mount: {}", mount.path().display());
    
    let options = fuser::Config::default();
    let res
        = fuser::spawn_mount(fs, mount_path_str, &options);

    let session = res.unwrap();
    let mount_path_a = mount.path().join("a");
    let mount_path_b = mount.path().join("b");

    let result = catch_unwind(AssertUnwindSafe(|| {
        test(lower.path(), &mount_path_a, &mount_path_b);
    }));

    if result.is_err() && debug {
        eprintln!("Test failed. FUSE is still mounted.");
        eprintln!("Press Enter to unmount...");

        let mut input = String::new();
        let _ = io::stdin().read_line(&mut input);
    }

    drop(session);

    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

fn write_file(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
}

fn expect_content(path: &Path, expected: &str) {
    let content = std::fs::read_to_string(path).unwrap();
    assert_eq!(content, expected);
}

fn should_not_exist(path: &Path) {
    assert!(!path.exists(), "Expected path {:?} to not exist", path);
}

fn should_exist(path: &Path) {
    assert!(path.exists(), "Expected path {:?} to exist", path);
}

#[test]
fn simple_write_test() {
    with_test_fs(|lower, mount_a, mount_b| {
        let name = "foo.txt";
        let content = "42\n";

        write_file(&mount_a.join(name), content);

        expect_content(&mount_a.join(name), content);
        expect_content(&mount_b.join(name), content);
        expect_content(&lower.join(name), content);

        let new_content = "43\n";

        write_file(&mount_b.join(name), new_content);
        expect_content(&mount_a.join(name), new_content);
        expect_content(&mount_b.join(name), new_content);
        expect_content(&lower.join(name), new_content);
    });
}

#[test]
fn simple_hardlink_test() {
    with_test_fs(|lower, mount_a, mount_b| {
        let target = "foo.txt";
        let link = "bar.txt";

        write_file(&mount_a.join(target), "42\n");

        // Cross device attempt
        let res = std::fs::hard_link(
            &mount_a.join(target),
            &mount_b.join(link)
        );
        assert!(
            res.unwrap_err().kind() == std::io::ErrorKind::CrossesDevices,
            "Expected cross-device hard link to fail"
        );

        expect_content(&mount_a.join(target), "42\n");
        expect_content(&mount_b.join(target), "42\n");
        expect_content(&lower.join(target), "42\n");
        should_not_exist(&mount_a.join(link));
        should_not_exist(&mount_b.join(link));
        should_not_exist(&lower.join(link));

        // Valid hard link within the same device
        let res = std::fs::hard_link(
            &mount_a.join(target),
            &mount_a.join(link)
        );
        assert_matches!(res, Ok(()), "Expected hard link to succeed");

        expect_content(&mount_a.join(target), "42\n");
        expect_content(&mount_a.join(link), "42\n");
        expect_content(&lower.join(target), "42\n");

        write_file(&mount_b.join(link), "43\n");

        expect_content(&mount_a.join(target), "43\n");
        expect_content(&mount_a.join(link), "43\n");
        expect_content(&lower.join(target), "43\n");
        expect_content(&lower.join(link), "43\n");
    });
}

#[test]
fn simple_rename_test() {
    with_test_fs(|lower, mount_a, mount_b| {
        let source = "foo.txt";
        let target = "bar.txt";

        write_file(&mount_a.join(source), "42\n");

        should_not_exist(&mount_a.join(target));
        should_not_exist(&mount_b.join(target));
        should_not_exist(&lower.join(target));

        // cross-device rename attempt should fail
        let res = std::fs::rename(&mount_a.join(source), &mount_b.join(target));
        assert!(
            res.unwrap_err().kind() == std::io::ErrorKind::CrossesDevices,
            "Expected cross-device rename to fail"
        );

        std::fs::rename(&mount_a.join(source), &mount_a.join(target)).unwrap();

        expect_content(&mount_a.join(target), "42\n");
        expect_content(&mount_b.join(target), "42\n");
        expect_content(&lower.join(target), "42\n");
        should_not_exist(&mount_a.join(source));
        should_not_exist(&mount_b.join(source));
        should_not_exist(&lower.join(source));

    });
}

#[test]
fn simple_rename_folder_test() {
    with_test_fs(|lower, mount_a, mount_b| {
        let source = "foo";
        let target = "bar";

        println!("Creating directory: {}", source);
        std::fs::create_dir(&mount_a.join(source)).unwrap();
        println!("Directory created: {}", source);

        should_not_exist(&mount_a.join(target));
        should_not_exist(&mount_b.join(target));
        should_not_exist(&lower.join(target));

        // cross-device rename attempt should fail
        let res = std::fs::rename(&mount_a.join(source), &mount_b.join(target));
        assert!(
            res.unwrap_err().kind() == std::io::ErrorKind::CrossesDevices,
            "Expected cross-device rename to fail"
        );

        println!("Renaming directory: {} -> {}", source, target);
        std::fs::rename(&mount_a.join(source), &mount_a.join(target)).unwrap();

        should_not_exist(&mount_a.join(source));
        should_not_exist(&mount_b.join(source));
        should_not_exist(&lower.join(source));
    });
}

#[test]
fn simple_remove_directory_test() {
    with_test_fs(|lower, mount_a, mount_b| {
        let dir = "foo";
        let file = "foo.txt";

        std::fs::create_dir(&mount_a.join(dir)).unwrap();

        should_exist(&mount_a.join(dir));
        should_exist(&mount_b.join(dir));
        should_exist(&lower.join(dir));

        // Create a file, so remove_dir() should fail

        write_file(&mount_a.join(dir).join(file), "42\n");

        should_exist(&mount_a.join(dir).join(file));
        should_exist(&mount_b.join(dir).join(file));
        should_exist(&lower.join(dir).join(file));
        expect_content(&mount_a.join(dir).join(file), "42\n");
        expect_content(&mount_b.join(dir).join(file), "42\n");
        expect_content(&lower.join(dir).join(file), "42\n");

        let res = std::fs::remove_dir(&mount_a.join(dir));
        assert!(
            res.unwrap_err().kind() == std::io::ErrorKind::DirectoryNotEmpty,
            "Expected remove_dir to fail for non-empty directory"
        );

        // Remove the file, so remove_dir() should succeed
        std::fs::remove_file(&mount_b.join(dir).join(file)).unwrap();
        std::fs::remove_dir(&mount_a.join(dir)).unwrap();

        should_not_exist(&mount_a.join(dir));
        should_not_exist(&mount_b.join(dir));
        should_not_exist(&lower.join(dir));
    });
}

#[test]
fn simple_readlink_test() {
    with_test_fs(|lower, _, mount_b| {
        let target = "foo";
        let link = "foo_link";

        write_file(&lower.join(target), "42\n");

        // by creating a symlink in the lower, we are indepentent of the symlink() implementation in the FUSE layer
        std::os::unix::fs::symlink(target, &lower.join(link)).unwrap();

        // readlink
        let res = std::fs::read_link(&mount_b.join(link)).unwrap();

        assert_eq!(res, path::PathBuf::from(target));
    });
}

#[test]
fn simple_symlink_test() {
    with_test_fs(|lower, mount_a, mount_b| {
        let target = "foo";
        let link = "foo_link";

        write_file(&lower.join(target), "42\n");

        std::os::unix::fs::symlink(target, &mount_a.join(link)).unwrap();

        let res = std::fs::read_link(&mount_b.join(link)).unwrap();
        assert_eq!(res, path::PathBuf::from(target));
    });
}

#[test]
fn simple_mknod_regular_file() {
    with_test_fs(|lower, mount_a, mount_b| {
        let name = "foo.txt";

        nix::sys::stat::mknod(
            &mount_a.join(name),
            nix::sys::stat::SFlag::S_IFREG,
            nix::sys::stat::Mode::from_bits_truncate(0o644),
            0
        ).unwrap();

        should_exist(&mount_a.join(name));
        should_exist(&mount_b.join(name));
        should_exist(&lower.join(name));

        let meta = std::fs::metadata(&mount_b.join(name)).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.mode(), 0o100644);
    });
}

#[test]
fn simple_mknod_char_device() {
    with_test_fs(|lower, mount_a, mount_b| {
        let name = "foo_char";

        nix::sys::stat::mknod(
            &mount_a.join(name),
            nix::sys::stat::SFlag::S_IFCHR,
            nix::sys::stat::Mode::from_bits_truncate(0o644),
            0
        ).unwrap();

        should_exist(&mount_a.join(name));
        should_exist(&mount_b.join(name));
        should_exist(&lower.join(name));

        let meta = std::fs::metadata(&mount_b.join(name)).unwrap();
        assert!(meta.file_type().is_char_device());
        assert_eq!(meta.mode(), 0o20644);
    });
}

#[test]
fn simple_fd_seek() {
    with_test_fs(|lower, mount_a, mount_b| {
        let name = "foo_fd";
        let content = "123456789\n";

        write_file(&mount_a.join(name), content);

        // here, we check seeking and so on.
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&mount_a.join(name))
            .unwrap();

        let mut buf = vec![0; 2];
        file.read(&mut buf).unwrap();

        assert_eq!(buf, b"12");

        file.seek(std::io::SeekFrom::Start(0)).unwrap();

        // read again
        let mut buf_again = vec![0; 2];
        file.read(&mut buf_again).unwrap();
        assert_eq!(buf_again, b"12");

        // read once more
        file.seek(std::io::SeekFrom::Start(7)).unwrap();

        let mut buf_once_more = vec![0; 2];
        file.read(&mut buf_once_more).unwrap();
        assert_eq!(buf_once_more, b"89");
    });
}

#[test]
fn simple_sync_file() {
    // This test only checks if the call runs sucessfully, since checking
    // on the lower file system if an fsync actually happened is non-trivial
    // and not checked here.

    with_test_fs(|lower, mount_a, mount_b| {
        let name = "foo_sync";

        write_file(&mount_a.join(name), "content");

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&mount_a.join(name))
            .unwrap();

        file.sync_all().unwrap();
    });
}
