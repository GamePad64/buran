//! Default `skills_dirs` fallback: `~/.agents/skills` when nothing is configured.

use buran_core::config::{ApiKey, Config, PermissionPolicy};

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
fn explicit_skills_dirs_get_the_project_default_appended() {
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
    // Explicit entries win their position; the project default is still
    // appended (deduped only when it equals an existing entry).
    assert_eq!(
        cfg.skills_dirs,
        vec![
            std::path::PathBuf::from("/tmp/custom-skills"),
            project.path().join(".agents/skills"),
        ]
    );
}

#[test]
fn tilde_and_env_vars_are_expanded_in_skills_dirs() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("buran.config.toml"),
        "skills_dirs = [\"~/.agents/skills\", \"$BURAN_TEST_SKILLS/nested\"]\n",
    )
    .unwrap();
    let cfg = Config::load(Some(project.path()), |name| {
        if name == "HOME" {
            Some("/home/testuser".into())
        } else {
            None
        }
    })
    .unwrap();
    // $BURAN_TEST_SKILLS is unset in the test process: shellexpand's `full`
    // leaves it as-is rather than failing.
    assert_eq!(
        cfg.skills_dirs,
        vec![
            std::path::PathBuf::from("/home/testuser/.agents/skills"),
            std::path::PathBuf::from("$BURAN_TEST_SKILLS/nested"),
            project.path().join(".agents/skills"),
        ]
    );
}

#[test]
fn project_default_skills_dir_is_dot_agents() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    // No `skills_dirs` anywhere: both defaults apply, global first, project second.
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
        vec![
            home.path().join(".agents/skills"),
            project.path().join(".agents/skills"),
        ]
    );
}

#[test]
fn explicit_skills_dirs_suppress_the_project_default_too() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("buran.config.toml"),
        format!(
            "skills_dirs = [\"{}\"]\n",
            project.path().join(".agents/skills").display()
        ),
    )
    .unwrap();
    // An explicit project path equal to the default must not be listed twice.
    let cfg = Config::load(Some(project.path()), |name| {
        if name == "HOME" {
            Some(home.path().to_string_lossy().into_owned())
        } else {
            None
        }
    })
    .unwrap();
    assert_eq!(cfg.skills_dirs, vec![project.path().join(".agents/skills")]);
}

// Keep imports honest if the first two tests drift away from the shared ones.
#[allow(dead_code)]
fn _type_witness(_c: (ApiKey, PermissionPolicy)) {}
