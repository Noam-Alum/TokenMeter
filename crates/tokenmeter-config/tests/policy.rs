//! `Policy::load` against the spec section 2 example and every rejection rule.

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tokenmeter_config::{Policy, PolicyError};

fn fixture_groups() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/groups")
}

/// Builds a `groups/` tree from `(relative path, contents)` pairs.
fn tree(files: &[(&str, &str)]) -> TempDir {
    let root = tempfile::tempdir().expect("create temp dir");
    for (relative, contents) in files {
        let path = root.path().join(relative);
        fs::create_dir_all(path.parent().expect("file has a parent")).expect("create dirs");
        fs::write(path, contents).expect("write file");
    }
    root
}

const GROUP_30: &str = "priority: 5\nslot_quota: '30%'\n";
const MEMBER_A: &str = "name: user-a\npriority: 1\n";
const MEMBER_B: &str = "name: user-b\npriority: 1\n";

fn group(slot_quota: &str) -> String {
    format!("priority: 1\nslot_quota: '{slot_quota}'\n")
}

fn load_err(files: &[(&str, &str)]) -> (TempDir, PolicyError) {
    let root = tree(files);
    let err = Policy::load(root.path()).expect_err("policy should be rejected");
    (root, err)
}

fn assert_parse_error(err: &PolicyError, expected: &Path) {
    match err {
        PolicyError::Parse { path, .. } => {
            assert_eq!(path, expected);
            // One line, so syslog files stay readable.
            assert!(!err.to_string().contains('\n'), "{err}");
        }
        other => panic!(
            "expected Parse error for {}, got {other:?}",
            expected.display()
        ),
    }
}

// Spec section 2: the cp example.
#[test]
fn loads_spec_section_2_cp_example() {
    let policy = Policy::load(fixture_groups()).expect("cp example is valid");

    let [cp] = policy.groups() else {
        panic!("expected exactly one group, got {:?}", policy.groups());
    };
    assert_eq!(cp.name(), "cp");
    assert_eq!(cp.priority(), 5);
    assert_eq!(cp.slot_quota().to_string(), "30%");
    assert!(!cp.is_out_of_band());

    let members: Vec<_> = cp
        .members()
        .iter()
        .map(|m| (m.label(), m.name(), m.priority()))
        .collect();
    assert_eq!(
        members,
        [
            ("alon", "ns1234354@EXAMPLE.TEST", 2),
            ("talya", "ns12312452@EXAMPLE.TEST", 5)
        ]
    );

    let (group, member) = policy
        .lookup("ns12312452@EXAMPLE.TEST")
        .expect("talya is known");
    assert_eq!((group.name(), member.label()), ("cp", "talya"));
    assert!(policy.lookup("ns0000000").is_none());
    assert!(
        policy.lookup("talya").is_none(),
        "the filename is only a label"
    );
}

#[test]
fn accepts_quotas_totalling_less_than_100() {
    let root = tree(&[
        ("a/config.yaml", &group("40%")),
        ("a/m.yaml", MEMBER_A),
        ("b/config.yaml", &group("59%")),
        ("b/m.yaml", MEMBER_B),
    ]);
    assert_eq!(Policy::load(root.path()).expect("valid").groups().len(), 2);
}

#[test]
fn accepts_quotas_totalling_exactly_100() {
    let root = tree(&[
        ("a/config.yaml", &group("70%")),
        ("a/m.yaml", MEMBER_A),
        ("b/config.yaml", &group("30%")),
        ("b/m.yaml", MEMBER_B),
    ]);
    assert!(Policy::load(root.path()).is_ok());
}

#[test]
fn accepts_all_out_of_band_groups_and_zero_priorities() {
    let root = tree(&[
        ("a/config.yaml", "priority: 0\nslot_quota: '0%'\n"),
        ("a/m.yaml", "name: user-a\npriority: 0\n"),
        ("b/config.yaml", "priority: 0\nslot_quota: '0%'\n"),
        ("b/m.yaml", "name: user-b\npriority: 0\n"),
    ]);
    let policy = Policy::load(root.path()).expect("valid");
    assert!(policy.groups().iter().all(|g| g.is_out_of_band()));
    assert_eq!(policy.lookup("user-b").map(|(_, m)| m.priority()), Some(0));
}

#[test]
fn ignores_stray_files_and_directories() {
    let root = tree(&[
        ("README.md", "not a group"),
        ("loose.yaml", "not: a group"),
        ("no-config/m.yaml", "anything: goes"),
        ("cp/config.yaml", GROUP_30),
        ("cp/a.yaml", MEMBER_A),
        ("cp/notes.txt", "ignored"),
        ("cp/old.yml", "ignored: true"),
        ("cp/nested/b.yaml", MEMBER_B),
    ]);
    let policy = Policy::load(root.path()).expect("valid");
    let [cp] = policy.groups() else {
        panic!("expected one group, got {:?}", policy.groups());
    };
    assert_eq!(cp.members().len(), 1);
    assert!(policy.lookup("user-b").is_none());
}

#[test]
fn rejects_quotas_totalling_more_than_100() {
    let (_root, err) = load_err(&[
        ("a/config.yaml", &group("70%")),
        ("a/m.yaml", MEMBER_A),
        ("b/config.yaml", &group("30.01%")),
        ("b/m.yaml", MEMBER_B),
        ("c/config.yaml", &group("0%")),
        ("c/m.yaml", "name: user-c\npriority: 1\n"),
    ]);
    match err {
        PolicyError::QuotasExceed {
            total_hundredths,
            groups,
        } => {
            assert_eq!(total_hundredths, 10_001);
            assert_eq!(groups, ["a", "b"]);
        }
        other => panic!("expected QuotasExceed, got {other:?}"),
    }
}

#[test]
fn accepts_fractional_quotas_totalling_exactly_100() {
    let root = tree(&[
        ("a/config.yaml", &group("33.3%")),
        ("a/m.yaml", MEMBER_A),
        ("b/config.yaml", &group("66.7%")),
        ("b/m.yaml", MEMBER_B),
    ]);
    assert!(Policy::load(root.path()).is_ok());
}

#[test]
fn rejects_invalid_quotas() {
    for value in [
        "30", "30.5", "\"30\"", "'101%'", "'-1%'", "'-'", "''", "[30]",
    ] {
        let config = format!("priority: 1\nslot_quota: {value}\n");
        let (root, err) = load_err(&[("a/config.yaml", &config), ("a/m.yaml", MEMBER_A)]);
        assert_parse_error(&err, &root.path().join("a/config.yaml"));
        assert!(err.to_string().contains("slot_quota"), "{value}: {err}");
    }
}

#[test]
fn rejects_missing_group_field() {
    let (root, err) = load_err(&[("a/config.yaml", "priority: 1\n"), ("a/m.yaml", MEMBER_A)]);
    assert_parse_error(&err, &root.path().join("a/config.yaml"));
    assert!(err.to_string().contains("slot_quota"), "{err}");
}

#[test]
fn rejects_missing_member_field() {
    let (root, err) = load_err(&[("a/config.yaml", GROUP_30), ("a/m.yaml", "priority: 1\n")]);
    assert_parse_error(&err, &root.path().join("a/m.yaml"));
    assert!(err.to_string().contains("name"), "{err}");
}

#[test]
fn rejects_unknown_key() {
    let (root, err) = load_err(&[
        ("a/config.yaml", GROUP_30),
        ("a/m.yaml", "name: user-a\npriority: 1\npriorty: 2\n"),
    ]);
    assert_parse_error(&err, &root.path().join("a/m.yaml"));
    assert!(err.to_string().contains("priorty"), "{err}");
}

#[test]
fn rejects_wrong_type() {
    let (root, err) = load_err(&[
        ("a/config.yaml", "priority: high\nslot_quota: '30%'\n"),
        ("a/m.yaml", MEMBER_A),
    ]);
    assert_parse_error(&err, &root.path().join("a/config.yaml"));
}

#[test]
fn rejects_negative_priority() {
    let (root, err) = load_err(&[
        ("a/config.yaml", GROUP_30),
        ("a/m.yaml", "name: user-a\npriority: -1\n"),
    ]);
    assert_parse_error(&err, &root.path().join("a/m.yaml"));
}

#[test]
fn rejects_empty_member_name() {
    let (root, err) = load_err(&[
        ("a/config.yaml", GROUP_30),
        ("a/m.yaml", "name: \"\"\npriority: 1\n"),
    ]);
    assert_parse_error(&err, &root.path().join("a/m.yaml"));
}

#[test]
fn rejects_member_in_two_groups() {
    let (root, err) = load_err(&[
        ("a/config.yaml", &group("10%")),
        ("a/x.yaml", MEMBER_A),
        ("b/config.yaml", &group("10%")),
        ("b/y.yaml", MEMBER_A),
    ]);
    match err {
        PolicyError::DuplicateMember {
            name,
            first,
            second,
        } => {
            assert_eq!(name, "user-a");
            assert_eq!(first, root.path().join("a/x.yaml"));
            assert_eq!(second, root.path().join("b/y.yaml"));
        }
        other => panic!("expected DuplicateMember, got {other:?}"),
    }
}

#[test]
fn rejects_member_twice_in_one_group() {
    let (root, err) = load_err(&[
        ("a/config.yaml", GROUP_30),
        ("a/x.yaml", MEMBER_A),
        ("a/y.yaml", MEMBER_A),
    ]);
    assert!(
        matches!(&err, PolicyError::DuplicateMember { second, .. } if *second == root.path().join("a/y.yaml")),
        "{err:?}"
    );
}

#[test]
fn rejects_group_without_members() {
    let (root, err) = load_err(&[("a/config.yaml", GROUP_30), ("a/notes.txt", "not a member")]);
    assert!(
        matches!(&err, PolicyError::EmptyGroup { dir } if *dir == root.path().join("a")),
        "{err:?}"
    );
}

#[test]
fn rejects_missing_root() {
    let root = tempfile::tempdir().expect("create temp dir");
    let missing = root.path().join("does-not-exist");
    let err = Policy::load(&missing).expect_err("missing root is rejected");
    assert!(
        matches!(&err, PolicyError::Io { path, .. } if *path == missing),
        "{err:?}"
    );
}
