use std::{
    io::{self, Read},
    path::Path,
    rc::Rc,
};

mod env;

#[derive(Clone, Debug)]
struct ApplicationEntry {
    id: Rc<str>,
    name: Rc<str>,
    exec: Option<Rc<str>>,
    icon: Option<Rc<str>>,
}

mod private {
    use super::*;

    pub fn available_applications<'a>(
        xdg_data_dirs: &[String],
        env_path: &[String],
        result: &'a mut Vec<ApplicationEntry>,
    ) -> &'a mut Vec<ApplicationEntry> {
        result.clear();

        let mut buffer = String::new();

        for dir in xdg_data_dirs {
            let dir = Path::new(&dir).join("applications");
            if dir.exists() {
                for entry in dir.read_dir().unwrap() {
                    let entry = entry.unwrap();
                    let path = entry.path();
                    if path
                        .extension()
                        .map(|ext| ext == "desktop")
                        .unwrap_or(false)
                    {
                        match extract_application_info(&path, env_path, &mut buffer) {
                            Ok(app) => result.push(app),
                            Err(err) => eprintln!("Error reading desktop file {:?}: {}", path, err),
                        }
                    }
                }
            }
        }

        result
    }

    pub fn extract_application_info(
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

            if line.starts_with("NoDisplay=true") {
                name = None;
                break;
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
            let id = Rc::from(
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .trim_end_matches(".desktop"),
            );
            return Ok(ApplicationEntry {
                id,
                name: Rc::from(name),
                exec: sanitize_exec(exec, env_path),
                icon: icon.map(|i| Rc::from(i)),
            });
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid desktop file",
        ))
    }

    pub fn sanitize_exec(exec: &str, env_path: &[String]) -> Option<Rc<str>> {
        const INTERPRETERS: &[&str] = &[
            "sh",
            "ash",
            "bash",
            "dash",
            "fish",
            "zsh",
            "powershell",
            "awk",
            "ruby",
            "perl",
            "lua",
            "php",
            "python",
            "python2",
            "python2.7",
            "python3",
            "node",
            "nodejs",
            "java",
            "dotnet",
            // Some of these are not interpreters, but we don't want to match them
            "false",
        ];

        const LAUNCHERS: &[&str] = &[
            "distrobox",
            "distrobox-enter",
            "toolbx",
            "toolbx-enter",
            "toolbox",
            "toolbox-enter",
            "flatpak",
            "env",
        ];

        for cmd in exec
            .split_ascii_whitespace()
            .map(|item| item.trim())
            .filter(|item| !item.is_empty() && !item.starts_with('-'))
            .map(|item| {
                let path = Path::new(item);
                return if path.is_absolute() {
                    Some(path.to_owned())
                } else {
                    for dir in env_path.into_iter() {
                        let path = Path::new(&dir).join(item);
                        if path.exists() {
                            return Some(path);
                        }
                    }
                    None
                };
            })
            .filter_map(|path| path)
            .skip_while(|item| {
                LAUNCHERS.contains(
                    &item
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .as_ref(),
                )
            })
        {
            let file_name = cmd.file_name().unwrap_or_default().to_string_lossy();
            if INTERPRETERS.contains(&file_name.as_ref()) {
                return None;
            }

            return Some(Rc::from(cmd.to_string_lossy()));
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gio::glib::translate::{from_glib_none, ToGlibPtr};
    use gio::prelude::{AppInfoExt, IconExt};

    use crate::env;

    use super::*;

    #[test]
    fn test_available_applications() {
        let mut result = Vec::new();
        private::available_applications(env::xdg_data_dirs(), env::path(), &mut result);

        let gio_app_info = gio::AppInfo::all()
            .iter()
            .filter_map(|app| {
                if !app.should_show() {
                    return None;
                }

                let id = app.id();
                if id.is_none() {
                    return None;
                }

                // the `g_app_info_get_executable` function is bugged and returns a NULL pointer
                // call it directly and check for NULL
                let executable =
                    unsafe { gio::ffi::g_app_info_get_executable(app.to_glib_none().0) };
                if executable.is_null() {
                    eprintln!("Executable is NULL for {:?}", id);
                    return None;
                }
                let executable: PathBuf = unsafe { from_glib_none(executable) };

                Some(ApplicationEntry {
                    id: Rc::from(app.id().unwrap().as_str()),
                    name: Rc::from(app.name().as_str()),
                    exec: Some(Rc::from(executable.to_string_lossy().to_string())),
                    icon: app
                        .icon()
                        .map(|icon| Rc::from(icon.to_string().unwrap().as_str())),
                })
            })
            .collect::<Vec<_>>();
        dbg!(gio_app_info);

        // dbg!(&result);

        assert!(!result.is_empty());
    }
}
