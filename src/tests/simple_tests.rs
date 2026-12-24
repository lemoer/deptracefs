use crate::lower::factory::init_fs;
use std::io;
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