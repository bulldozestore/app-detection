use std::collections::HashMap;
use std::io::{self, Read};
use std::path::Path;
use std::rc::Rc;

use crate::exec::parse_exec;
use crate::ApplicationEntry;

pub(crate) fn installed_apps_impl(
    xdg_data_dirs: &[String],
    env_path: &[String],
) -> HashMap<Rc<str>, ApplicationEntry> {
    let mut result = HashMap::new();
    let mut buffer = String::new();

    for dir in xdg_data_dirs {
        let dir = Path::new(&dir).join("applications");
        if dir.exists() {
            let dir = match dir.read_dir() {
                Ok(dc) => dc,
                Err(e) => {
                    log::warn!("Failed to read directory '{}': {:?}", dir.display(), e);
                    continue;
                }
            };

            for entry in dir {
                let entry = match entry {
                    Ok(e) => e,
                    Err(e) => {
                        log::warn!("Failed to read entry directory entry: {:?}", e);
                        continue;
                    }
                };

                let path = entry.path();
                if path
                    .extension()
                    .map(|ext| ext == "desktop")
                    .unwrap_or(false)
                {
                    match extract_application_info(&path, env_path, &mut buffer) {
                        Ok(app) => {
                            result.entry(app.id.clone()).or_insert(app);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    result
}

fn extract_application_info(
    path: &Path,
    env_path: &[String],
    buffer: &mut String,
) -> io::Result<ApplicationEntry> {
    buffer.clear();
    std::fs::File::options()
        .read(true)
        .open(path)?
        .read_to_string(buffer)?;

    let desktop_file_content = buffer;

    let mut name = None;
    let mut exec = None;
    let mut icon = None;

    let mut desktop_entry_group_found = false;
    for line in desktop_file_content.split('\n') {
        if line != "[Desktop Entry]" && !desktop_entry_group_found {
            continue;
        }

        if line == "[Desktop Entry]" {
            desktop_entry_group_found = true;
            continue;
        }

        if line.starts_with("NoDisplay=") {
            if line[10..].trim() == "true" {
                name = None;
                break;
            }
        }

        if line.starts_with("Hidden=") {
            if line[7..].trim() == "true" {
                name = None;
                break;
            }
        }

        if line.starts_with("Type=") {
            if line[5..].trim() != "Application" {
                name = None;
                break;
            }
        }

        if line.starts_with("Name=") {
            name = Some(&line[5..]);
        } else if line.starts_with("Exec=") {
            exec = Some(&line[5..]);
        } else if line.starts_with("Icon=") {
            icon = Some(&line[5..]);
        } else if line.starts_with("[") {
            break;
        }
    }

    if let (Some(name), Some(exec)) = (name, exec) {
        let Some(file_name) = path.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The file name of the Desktop file could not be determined",
            ));
        };
        let file_name = file_name.to_string_lossy();

        let app_id = file_name
            .strip_suffix(".desktop")
            .map(|id| Rc::<str>::from(id))
            .unwrap_or(Rc::<str>::from(file_name));

        let (exec_path, exec_args) = parse_exec(exec, env_path);

        return Ok(ApplicationEntry {
            id: app_id,
            name: Rc::from(name),
            exec: exec_path,
            exec_args,
            icon: icon.map(|i| Rc::from(i)),
        });
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "Desktop file does not describe a valid user-facing application",
    ))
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
