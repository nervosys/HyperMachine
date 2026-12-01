//! `hm --version` names the commit it was built from, so that two builds of
//! one release (a broken one and its fix) can be told apart.

use std::process::Command;

#[test]
fn the_version_names_the_commit_built_from() {
    let output = Command::new(env!("CARGO_BIN_EXE_hm"))
        .arg("--version")
        .output()
        .expect("run hm --version");
    assert!(output.status.success(), "{output:?}");
    let shown = String::from_utf8(output.stdout).expect("utf-8");
    let release = env!("CARGO_PKG_VERSION");
    assert!(shown.starts_with(&format!("hm {release}")), "{shown}");

    let head = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    match head {
        Some(head) if std::env::var_os("HM_BUILD_COMMIT").is_none() => {
            assert_eq!(shown.trim(), format!("hm {release} ({head})"));
        }
        _ => eprintln!("no repository here: {shown}"),
    }
}
