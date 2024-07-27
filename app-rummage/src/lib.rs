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

fn all_applications() -> Vec<ApplicationEntry> {
    private::all_applications(env::xdg_data_dirs(), env::path())
}

mod private {
    use super::*;

    pub fn all_applications<'a>(
        xdg_data_dirs: &[String],
        env_path: &[String],
    ) -> Vec<ApplicationEntry> {
        let mut result = vec![];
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
                            _ => {}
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
            let id = Rc::<str>::from(
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .trim_end_matches(".desktop"),
            );
            if id.as_ref().starts_with("jetbrains") {
                println!("Skipping jetbrains");
            }
            return Ok(ApplicationEntry {
                id,
                name: Rc::from(name),
                exec: sanitize_exec(exec, env_path),
                icon: icon.map(|i| Rc::from(i)),
            });
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Desktop file is missing Name or Exec field",
        ))
    }

    pub fn sanitize_exec(exec: &str, env_path: &[String]) -> Option<Rc<str>> {
        const CMDLINE_PROGRAMS: &[&str] = &[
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
            // coreutils
            "arch",
            "cp",
            "stty",
            "base32",
            "date",
            "base64",
            "dd",
            "basename",
            "df",
            "basenc",
            "expr",
            "cat",
            "install",
            "chcon",
            "join",
            "chgrp",
            "ls",
            "chmod",
            "more",
            "chown",
            "numfmt",
            "chroot",
            "od",
            "cksum",
            "pr",
            "comm",
            "printf",
            "csplit",
            "sort",
            "cut",
            "split",
            "dircolors",
            "tac",
            "dirname",
            "tail",
            "du",
            "test",
            "echo",
            "env",
            "expand",
            "factor",
            "false",
            "fmt",
            "fold",
            "groups",
            "hashsum",
            "head",
            "hostid",
            "hostname",
            "id",
            "kill",
            "link",
            "ln",
            "logname",
            "md5sum",
            "sha1sum",
            "sha224sum",
            "sha256sum",
            "sha384sum",
            "sha512sum",
            "mkdir",
            "mkfifo",
            "mknod",
            "mktemp",
            "mv",
            "nice",
            "nl",
            "nohup",
            "nproc",
            "paste",
            "pathchk",
            "pinky",
            "printenv",
            "ptx",
            "pwd",
            "readlink",
            "realpath",
            "relpath",
            "rm",
            "rmdir",
            "runcon",
            "seq",
            "shred",
            "shuf",
            "sleep",
            "stat",
            "stdbuf",
            "sum",
            "sync",
            "tee",
            "timeout",
            "touch",
            "tr",
            "true",
            "truncate",
            "tsort",
            "tty",
            "uname",
            "unexpand",
            "uniq",
            "unlink",
            "uptime",
            "users",
            "wc",
            "who",
            "whoami",
            "yes",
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
                let path = Path::new(item.trim_start_matches('"').trim_end_matches('"'));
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
            if CMDLINE_PROGRAMS.contains(&file_name.as_ref()) {
                return None;
            }

            return Some(Rc::from(cmd.to_string_lossy()));
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use crate::env;

    use super::*;

    #[test]
    fn test_available_applications() {
        let result = private::all_applications(env::xdg_data_dirs(), env::path());
        dbg!(&result);

        assert!(!result.is_empty());
    }
}
