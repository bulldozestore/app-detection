use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::ApplicationEntry;
use crate::exec::parse_exec;

enum DesktopEntryOutcome {
    Entry(ApplicationEntry),
    HiddenTombstone,
    Ignore,
}

fn walk_desktop_files(
    root: &Path,
    current: &Path,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<(Rc<str>, PathBuf)>,
) {
    let Ok(canon_dir) = current.canonicalize() else {
        return;
    };
    if !visited_dirs.insert(canon_dir) {
        return;
    }

    let Ok(entries) = current.read_dir() else {
        return;
    };
    let mut dirents: Vec<std::fs::DirEntry> = entries.filter_map(Result::ok).collect();
    dirents.sort_by_key(|e| e.path());

    for entry in dirents {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        // Never follow directory symlinks to prevent loops and escaping `root`.
        if ft.is_dir() {
            walk_desktop_files(root, &path, visited_dirs, out);
        } else if (ft.is_file() || ft.is_symlink())
            && path.extension().is_some_and(|ext| ext == "desktop")
        {
            if ft.is_symlink() {
                let Ok(target) = path.canonicalize() else {
                    continue;
                };
                if !target.is_file() {
                    continue;
                }
            }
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

fn current_desktops() -> Vec<String> {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

pub(crate) fn installed_apps_impl(
    xdg_data_dirs: &[String],
    env_path: &[String],
) -> HashMap<Rc<str>, ApplicationEntry> {
    let mut result = HashMap::new();
    let mut suppressed_ids: HashSet<Rc<str>> = HashSet::new();
    let mut buffer = String::new();
    let locale_keys = current_locale_keys();
    let desktops = current_desktops();

    for dir in xdg_data_dirs {
        let apps_dir = Path::new(&dir).join("applications");
        if !apps_dir.exists() {
            continue;
        }
        let mut files = Vec::new();
        let mut visited_dirs = HashSet::new();
        walk_desktop_files(&apps_dir, &apps_dir, &mut visited_dirs, &mut files);

        for (app_id, path) in files {
            if result.contains_key(&app_id) || suppressed_ids.contains(&app_id) {
                continue;
            }
            match extract_application_info(
                &path,
                &app_id,
                env_path,
                &locale_keys,
                &desktops,
                &mut buffer,
            ) {
                Ok(DesktopEntryOutcome::Entry(app)) => {
                    result.insert(app_id, app);
                }
                Ok(DesktopEntryOutcome::HiddenTombstone) => {
                    suppressed_ids.insert(app_id);
                }
                Ok(DesktopEntryOutcome::Ignore) | Err(_) => {}
            }
        }
    }

    result
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

fn try_exec_valid(try_exec: &str, env_path: &[String]) -> bool {
    let trimmed = try_exec.trim();
    if trimmed.is_empty() {
        return false;
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return is_executable_file(p);
    }
    env_path
        .iter()
        .any(|dir| is_executable_file(&Path::new(dir).join(p)))
}

fn desktop_list_matches(value: &str, current: &[String]) -> bool {
    value
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|entry| current.iter().any(|cur| cur == &entry.to_ascii_lowercase()))
}

fn extract_application_info(
    path: &Path,
    app_id: &Rc<str>,
    env_path: &[String],
    locale_keys: &[String],
    current_desktops: &[String],
    buffer: &mut String,
) -> io::Result<DesktopEntryOutcome> {
    buffer.clear();
    std::fs::File::options()
        .read(true)
        .open(path)?
        .read_to_string(buffer)?;

    let mut name: Option<&str> = None;
    let mut localized_name: Option<&str> = None;
    let mut exec: Option<&str> = None;
    let mut icon: Option<&str> = None;
    let mut dbus_activatable = false;
    let mut entry_type: Option<&str> = None;
    let mut only_show_in: Option<&str> = None;
    let mut not_show_in: Option<&str> = None;
    let mut try_exec: Option<&str> = None;
    let mut hidden = false;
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

        if let Some(rest) = line.strip_prefix("Hidden=") {
            if rest.trim() == "true" {
                hidden = true;
            }
        } else if let Some(rest) = line.strip_prefix("Type=") {
            entry_type = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("TryExec=") {
            try_exec = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("OnlyShowIn=") {
            only_show_in = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("NotShowIn=") {
            not_show_in = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("DBusActivatable=") {
            dbus_activatable = rest.trim() == "true";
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

    if hidden {
        return Ok(DesktopEntryOutcome::HiddenTombstone);
    }

    if entry_type != Some("Application") {
        return Ok(DesktopEntryOutcome::Ignore);
    }

    if let Some(te) = try_exec {
        if !try_exec_valid(te, env_path) {
            return Ok(DesktopEntryOutcome::Ignore);
        }
    }

    if !current_desktops.is_empty() {
        if let Some(only) = only_show_in {
            if !desktop_list_matches(only, current_desktops) {
                return Ok(DesktopEntryOutcome::Ignore);
            }
        }
        if let Some(not) = not_show_in {
            if desktop_list_matches(not, current_desktops) {
                return Ok(DesktopEntryOutcome::Ignore);
            }
        }
    }

    let Some(name) = localized_name.or(name) else {
        return Ok(DesktopEntryOutcome::Ignore);
    };

    let (exec_path, exec_args) = match exec {
        Some(e) => parse_exec(e, env_path),
        None if dbus_activatable => (None, Vec::new()),
        None => return Ok(DesktopEntryOutcome::Ignore),
    };

    Ok(DesktopEntryOutcome::Entry(ApplicationEntry {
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
    use std::os::unix::fs::symlink;

    #[test]
    fn installed_apps_user_dir_wins_on_duplicate_id() {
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
    fn installed_apps_honors_hidden_tombstone_vs_nodisplay_and_invalid_entries() {
        let test_root =
            std::env::temp_dir().join(format!("app_rummage_hidden_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&test_root);

        let user_dir = test_root.join("user");
        let sys_dir = test_root.join("system");
        let user_apps = user_dir.join("applications");
        let sys_apps = sys_dir.join("applications");
        std::fs::create_dir_all(user_apps.join("nested")).unwrap();
        std::fs::create_dir_all(&sys_apps).unwrap();

        // User Hidden=true suppresses system entry with same ID
        std::fs::write(
            user_apps.join("org.example.Hidden.desktop"),
            "[Desktop Entry]\nHidden=true\n",
        )
        .unwrap();
        std::fs::write(
            sys_apps.join("org.example.Hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden\nExec=/usr/bin/true\n",
        )
        .unwrap();

        // NoDisplay=true still allows process/app identification
        std::fs::write(
            user_apps.join("org.example.NoDisplay.desktop"),
            "[Desktop Entry]\nType=Application\nName=NoDisplay\nExec=/usr/bin/true\nNoDisplay=true\n",
        )
        .unwrap();

        // Incomplete user file does NOT suppress valid system entry
        std::fs::write(
            user_apps.join("org.example.Incomplete.desktop"),
            "[Desktop Entry]\nType=Application\nName=Broken\n",
        )
        .unwrap();
        std::fs::write(
            sys_apps.join("org.example.Incomplete.desktop"),
            "[Desktop Entry]\nType=Application\nName=SystemFallback\nExec=/usr/bin/true\n",
        )
        .unwrap();

        // Unsupported Type=Link ignored
        std::fs::write(
            user_apps.join("org.example.Link.desktop"),
            "[Desktop Entry]\nType=Link\nName=Link\nURL=https://example.org\n",
        )
        .unwrap();

        // Non-executable TryExec ignored, executable TryExec accepted
        let nonexec = test_root.join("nonexec");
        let exec_ok = test_root.join("exec_ok");
        std::fs::write(&nonexec, "#!/bin/sh\n").unwrap();
        std::fs::write(&exec_ok, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&nonexec, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&exec_ok, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::write(
            user_apps.join("org.example.NonExecTry.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=NonExec\nTryExec={}\nExec=/usr/bin/true\n",
                nonexec.display()
            ),
        )
        .unwrap();
        std::fs::write(
            user_apps.join("nested/App.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Nested\nTryExec={}\nExec=/usr/bin/true\n",
                exec_ok.display()
            ),
        )
        .unwrap();

        // Circular and external directory symlinks must not loop or escape
        let outside = test_root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("Escape.desktop"),
            "[Desktop Entry]\nType=Application\nName=Escape\nExec=/usr/bin/true\n",
        )
        .unwrap();
        let _ = symlink(&user_apps, user_apps.join("loop_link"));
        let _ = symlink(&outside, user_apps.join("outside_link"));

        let dirs = vec![
            user_dir.to_string_lossy().into_owned(),
            sys_dir.to_string_lossy().into_owned(),
        ];
        let result = installed_apps_impl(&dirs, &[]);

        assert!(!result.contains_key("org.example.Hidden"));
        assert!(result.contains_key("org.example.NoDisplay"));
        assert_eq!(
            result
                .get("org.example.Incomplete")
                .map(|a| a.name.as_ref()),
            Some("SystemFallback")
        );
        assert!(!result.contains_key("org.example.Link"));
        assert!(!result.contains_key("org.example.NonExecTry"));
        assert!(result.contains_key("nested-App"));
        assert!(!result.contains_key("outside_link-Escape"));

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn test_available_applications() {
        let result = installed_apps_impl(crate::env::xdg_data_dirs(), crate::env::path());
        dbg!(&result);
    }
}
