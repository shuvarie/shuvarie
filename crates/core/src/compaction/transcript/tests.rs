use super::*;

/// A fresh directory under the system temporary directory.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "shuvarie-transcript-{name}-{}-{}",
        std::process::id(),
        stamp()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

#[test]
fn a_region_is_written_where_the_footer_can_name_it() {
    let root = scratch("write");
    let session = uuid::Uuid::now_v7();
    let path = write_in(&root, session, "the conversation being replaced").expect("written");
    assert!(path.starts_with(root.join("compaction")));
    assert_eq!(
        fs::read_to_string(&path).expect("readable"),
        "the conversation being replaced"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn an_oversized_region_keeps_its_newest_part_and_says_so() {
    let text = format!("{}{}", "old ".repeat(MAX_TRANSCRIPT_BYTES / 4), "newest");
    let capped = capped(&text);
    assert!(
        capped.len() <= MAX_TRANSCRIPT_BYTES + 200,
        "{}",
        capped.len()
    );
    assert!(capped.starts_with("[… "), "the cut is named");
    assert!(capped.ends_with("newest"), "the newest part is kept");
}

#[test]
fn a_region_that_fits_is_written_whole() {
    assert_eq!(capped("short"), "short");
}

#[test]
fn a_session_keeps_only_its_newest_regions() {
    let root = scratch("prune");
    let session = uuid::Uuid::now_v7();
    for at in 0..(KEPT_TRANSCRIPTS + 3) {
        write_in(&root, session, &format!("region {at}")).expect("written");
    }
    let dir = root
        .join("compaction")
        .join(component(&session.to_string()));
    let kept = fs::read_dir(&dir).expect("readable").count();
    assert_eq!(kept, KEPT_TRANSCRIPTS, "the oldest regions are dropped");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_session_id_cannot_escape_the_data_directory() {
    // The invariant, not the spelling: one path component, no separators, and
    // nothing that names a parent or a hidden sibling.
    for id in ["../../etc/passwd", "..hidden", "a/b", ".", "..", "x y"] {
        let component = component(id);
        assert!(
            !component.contains('/'),
            "{id:?} kept a separator: {component}"
        );
        assert!(
            !component.starts_with('.'),
            "{id:?} still hides: {component}"
        );
        assert!(!component.is_empty(), "{id:?} vanished");
        assert_eq!(
            std::path::Path::new(&component).components().count(),
            1,
            "{id:?} spans more than one component: {component}"
        );
    }
    // An ordinary id is left alone.
    assert_eq!(component("a-b_c.1"), "a-b_c.1");
    // Nothing usable still names a directory.
    assert_eq!(component(""), "session");
    // Long ids are cut to leave room for a file name beside them.
    assert!(component(&"x".repeat(200)).len() <= 64);
}

#[test]
fn a_missing_data_directory_yields_no_pointer() {
    // A path that cannot be created is not a failed compaction, only a
    // checkpoint without a pointer.
    assert!(write_in(Path::new("/proc/does-not-exist"), uuid::Uuid::now_v7(), "x").is_none());
}
