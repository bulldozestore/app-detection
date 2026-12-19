use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::ApplicationEntry;
use crate::exec::parse_exec;

fn walk_desktop_files(root: &Path, current: &Path, out: &mut Vec<(Rc<str>, PathBuf)>) {
    let Ok(entries) = current.read_dir() else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if path.is_dir() {
            walk_desktop_files(root, &path, out);
        } else if path.extension().is_some_and(|ext| ext == "desktop") {
            if let Ok(rel) = path.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().replace('/', "-");
                let app_id = rel_str
                    .strip_suffix(".desktop")
                    .unwrap_or(&rel_str)
                    .to_string();
                out.push((Rc::<str>::from(app_id), path));
            }
        }
    }
}

fn current_locale_keys() -> Vec<String> {
    let mut keys = Vec::new();
    let lang = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    let base = lang.split('.').next().unwrap_or("").trim();
    if !base.is_empty() && base != "C" && base != "POSIX" {
        keys.push(format!("Name[{base}]="));
        if let Some((short, _)) = base.split_once('_') {
            keys.push(format!("Name[{short}]="));
        }
    }
    keys
}

pub(crate) fn installed_apps_impl(
    xdg_data_dirs: &[String],
    env_path: &[String],
) -> HashMap<Rc<str>, ApplicationEntry> {
    let mut result = HashMap::new();
    let mut suppressed_ids: HashSet<Rc<str>> = HashSet::new();
    let mut buffer = String::new();
    let locale_keys = current_locale_keys();

    for dir in xdg_data_dirs {
        let apps_dir = Path::new(&dir).join("applications");
        if !apps_dir.exists() {
            continue;
        }
        let mut files = Vec::new();
        walk_desktop_files(&apps_dir, &apps_dir, &mut files);

        for (app_id, path) in files {
            if result.contains_key(&app_id) || suppressed_ids.contains(&app_id) {
                continue;
            }
            match extract_application_info(&path, &app_id, env_path, &locale_keys, &mut buffer) {
                Ok(Some(app)) => {
                    result.insert(app_id, app);
                }
                Ok(None) => {
                    suppressed_ids.insert(app_id);
                }
                Err(_) => {}
            }
        }
    }

    result
}

fn try_exec_valid(try_exec: &str, env_path: &[String]) -> bool {
    let p = Path::new(try_exec.trim());
    if p.is_absolute() {
        return p.is_file();
    }
    env_path.iter().any(|dir| Path::new(dir).join(p).is_file())
}

fn extract_application_info(
    path: &Path,
    app_id: &Rc<str>,
    env_path: &[String],
    locale_keys: &[String],
    buffer: &mut String,
) -> io::Result<Option<ApplicationEntry>> {
    buffer.clear();
    std::fs::File::options()
        .read(true)
        .open(path)?
        .read_to_string(buffer)?;

    let mut name: Option<&str> = None;
    let mut localized_name: Option<&str> = None;
    let mut exec: Option<&str> = None;
    let mut icon: Option<&str> = None;
    let mut in_group = false;

    for raw_line in buffer.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if !in_group {
            if line == "[Desktop Entry]" {
                in_group = true;
            }
            continue;
        }

        // A new group header ends the [Desktop Entry] section.
        if line.starts_with('[') {
            break;
        }

        if let Some(rest) = line.strip_prefix("NoDisplay=") {
            if rest.trim() == "true" {
                return Ok(None);
            }
        } else if let Some(rest) = line.strip_prefix("Hidden=") {
            if rest.trim() == "true" {
                return Ok(None);
            }
        } else if let Some(rest) = line.strip_prefix("Type=") {
            if rest.trim() != "Application" {
                return Ok(None);
            }
        } else if let Some(rest) = line.strip_prefix("TryExec=") {
            if !try_exec_valid(rest, env_path) {
                return Ok(None);
            }
        } else if let Some(rest) = line.strip_prefix("Name=") {
            name = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("Exec=") {
            exec = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("Icon=") {
            icon = Some(rest.trim());
        } else if localized_name.is_none() {
            for k in locale_keys {
                if let Some(rest) = line.strip_prefix(k.as_str()) {
                    localized_name = Some(rest.trim());
                    break;
                }
            }
        }
    }

    let (Some(name), Some(exec)) = (localized_name.or(name), exec) else {
        return Ok(None);
    };

    let (exec_path, exec_args) = parse_exec(exec, env_path);

    Ok(Some(ApplicationEntry {
        id: app_id.clone(),
        name: Rc::from(name),
        exec: exec_path,
        exec_args,
        icon: icon.map(Rc::from),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_apps_user_dir_wins_on_duplicate_id() {
        // Build two fake XDG data dirs with the same desktop id and verify that
        // the one listed first (user dir) shadows the later one (system dir).
        let test_root =
            std::env::temp_dir().join(format!("app_rummage_xdg_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&test_root);

        let user_dir = test_root.join("user");
        let system_dir = test_root.join("system");
        std::fs::create_dir_all(user_dir.join("applications")).unwrap();
        std::fs::create_dir_all(system_dir.join("applications")).unwrap();

        std::fs::write(
            user_dir.join("applications/org.example.Demo.desktop"),
            "[Desktop Entry]\nType=Application\nName=Demo (User)\nExec=/usr/bin/true\n",
        )
        .unwrap();
        std::fs::write(
            system_dir.join("applications/org.example.Demo.desktop"),
            "[Desktop Entry]\nType=Application\nName=Demo (System)\nExec=/usr/bin/true\n",
        )
        .unwrap();

        let dirs = vec![
            user_dir.to_string_lossy().into_owned(),
            system_dir.to_string_lossy().into_owned(),
        ];
        let result = installed_apps_impl(&dirs, &[]);

        let app = result
            .get("org.example.Demo")
            .expect("duplicate-id app should still be present");
        assert_eq!(app.name.as_ref(), "Demo (User)");

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn installed_apps_honors_hidden_and_nodisplay() {
        let test_root =
            std::env::temp_dir().join(format!("app_rummage_hidden_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&test_root);

        let apps_dir = test_root.join("applications");
        std::fs::create_dir_all(&apps_dir).unwrap();

        std::fs::write(
            apps_dir.join("org.example.Hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden\nExec=/usr/bin/true\nHidden=true\n",
        )
        .unwrap();
        std::fs::write(
            apps_dir.join("org.example.NoDisplay.desktop"),
            "[Desktop Entry]\nType=Application\nName=NoDisplay\nExec=/usr/bin/true\nNoDisplay=true\n",
        )
        .unwrap();
        std::fs::write(
            apps_dir.join("org.example.Visible.desktop"),
            "[Desktop Entry]\nType=Application\nName=Visible\nExec=/usr/bin/true\n",
        )
        .unwrap();

        let dirs = vec![test_root.to_string_lossy().into_owned()];
        let result = installed_apps_impl(&dirs, &[]);

        assert!(!result.contains_key("org.example.Hidden"));
        assert!(!result.contains_key("org.example.NoDisplay"));
        assert!(result.contains_key("org.example.Visible"));

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn test_available_applications() {
        let result = installed_apps_impl(crate::env::xdg_data_dirs(), crate::env::path());
        dbg!(&result);
    }
}
