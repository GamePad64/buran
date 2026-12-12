//! Default `skills_dirs` fallback: `~/.agents/skills` when nothing is configured.

use buran::config::{ApiKey, Config, PermissionPolicy};

#[test]
fn default_skills_dir_is_home_agents_skills() {
    let home = tempfile::tempdir().unwrap();
    // No `skills_dirs` anywhere in config: the loader falls back to
    // `~/.agents/skills` (the cross-harness convention).
    let cfg = Config::load(None, |name| {
        if name == "HOME" {
            Some(home.path().to_string_lossy().into_owned())
        } else {
            None
        }
    })
    .unwrap();
    assert_eq!(cfg.skills_dirs, vec![home.path().join(".agents/skills")]);
}

#[test]
fn explicit_skills_dirs_disable_the_default() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("buran.config.toml"),
        "skills_dirs = [\"/tmp/custom-skills\"]\n",
    )
    .unwrap();
    let cfg = Config::load(Some(project.path()), |name| {
        if name == "HOME" {
            Some(home.path().to_string_lossy().into_owned())
        } else {
            None
        }
    })
    .unwrap();
    assert_eq!(
        cfg.skills_dirs,
        vec![std::path::PathBuf::from("/tmp/custom-skills")]
    );
}

// Keep imports honest if the first two tests drift away from the shared ones.
#[allow(dead_code)]
fn _type_witness(_c: (ApiKey, PermissionPolicy)) {}
