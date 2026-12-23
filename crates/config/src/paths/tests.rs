use super::*;
use crate::paths::global_dir_lock;

#[test]
fn state_dir_honours_the_relocation_override() {
    let _lock = global_dir_lock();
    let home = tempfile::tempdir().unwrap();
    // SAFETY: serialized behind `global_dir_lock`.
    unsafe { std::env::set_var(STATE_HOME_ENV, home.path()) };
    let dir = state_dir().unwrap();
    // SAFETY: restoring the test process env.
    unsafe { std::env::remove_var(STATE_HOME_ENV) };

    assert_eq!(dir, home.path().join(DATA_DIR_NAME));
}

#[test]
fn state_dir_names_the_per_user_state_of_this_platform() {
    // The XDG state home on Linux, the local app-data directory on Windows,
    // the application-support directory on macOS: whatever the platform
    // has, the state lives one directory down in Shuvarie's own name.
    let Ok(dir) = state_dir() else {
        return; // no state directory for this platform/user
    };
    assert!(dir.ends_with(DATA_DIR_NAME), "{}", dir.display());
    assert!(
        dir.parent().is_some_and(|parent| parent != dir),
        "the state lives inside a platform directory"
    );
}

#[test]
fn profile_names_split_dev_and_release() {
    if cfg!(debug_assertions) {
        assert_eq!(CONFIG_DIR_NAME, "shuvarie-dev");
        assert_eq!(LOCAL_CONFIG_FILE_NAME, "shuvarie-dev.kdl");
        assert_eq!(WORKSPACE_DIR_NAME, ".shuvarie-dev");
    } else {
        assert_eq!(CONFIG_DIR_NAME, "shuvarie");
        assert_eq!(LOCAL_CONFIG_FILE_NAME, "shuvarie.kdl");
        assert_eq!(WORKSPACE_DIR_NAME, ".shuvarie");
    }
}
