use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::OnceLock;

fn cmdline_programs() -> &'static HashSet<&'static str> {
    static CMDLINE_PROGRAMS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    CMDLINE_PROGRAMS.get_or_init(|| parse_table(include_str!("exec_tables/cmdline_programs.txt")))
}

fn transparent_launchers() -> &'static HashSet<&'static str> {
    static TRANSPARENT_LAUNCHERS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    TRANSPARENT_LAUNCHERS
        .get_or_init(|| parse_table(include_str!("exec_tables/transparent_launchers.txt")))
}

fn opaque_launchers() -> &'static HashSet<&'static str> {
    static OPAQUE_LAUNCHERS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    OPAQUE_LAUNCHERS.get_or_init(|| parse_table(include_str!("exec_tables/opaque_launchers.txt")))
}

fn parse_table(contents: &'static str) -> HashSet<&'static str> {
    contents
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Tokenizes a Desktop Entry `Exec=` string respecting double quotes and backslash escapes
/// without invoking a shell.
pub(crate) fn split_desktop_exec(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_quotes = false;
    let mut chars = exec.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => {
                    in_quotes = false;
                }
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '`' | '$' | '\\') {
                            current.push(chars.next().unwrap());
                        } else {
                            current.push('\\');
                        }
                    } else {
                        current.push('\\');
                    }
                }
                _ => current.push(c),
            }
        } else {
            match c {
                c if c.is_ascii_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '"' => {
                    in_quotes = true;
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                _ => {
                    in_token = true;
                    current.push(c);
                }
            }
        }
    }

    if in_token {
        tokens.push(current);
    }

    tokens
}

pub(crate) fn parse_exec(exec: &str, env_path: &[String]) -> (Option<Rc<str>>, Vec<Rc<str>>) {
    let tokens = split_desktop_exec(exec);

    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i].as_str();

        // Options ("-x", "--foo=bar") can precede the binary (e.g. `env -i my-app`);
        // they don't name the binary, but they DO belong in the returned argv when
        // the binary is eventually found. We just skip them for the binary search.
        if token.starts_with('-') {
            i += 1;
            continue;
        }

        let candidate = Path::new(token);
        let resolved = if candidate.is_absolute() {
            Some(candidate.to_owned())
        } else {
            env_path
                .iter()
                .map(|dir| Path::new(dir).join(token))
                .find(|p| p.exists())
        };

        let Some(resolved) = resolved.and_then(|p| p.canonicalize().ok()) else {
            i += 1;
            continue;
        };

        let file_name = resolved.file_name().unwrap_or_default().to_string_lossy();

        if opaque_launchers().contains(file_name.as_ref()) {
            return (None, Vec::new());
        }

        if transparent_launchers().contains(file_name.as_ref()) {
            i += 1;
            continue;
        }

        if cmdline_programs().contains(file_name.as_ref()) {
            return (None, Vec::new());
        }

        let exec_path = Rc::<str>::from(resolved.to_string_lossy().as_ref());
        let args: Vec<Rc<str>> = tokens[i..]
            .iter()
            .map(|t| Rc::<str>::from(t.as_str()))
            .collect();
        return (Some(exec_path), args);
    }

    (None, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_fake_path(test_name: &str, names: &[&str]) -> (PathBuf, Vec<String>) {
        let dir =
            std::env::temp_dir().join(format!("app_rummage_{}_{}", test_name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in names {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        let env_path = vec![dir.to_string_lossy().into_owned()];
        (dir, env_path)
    }

    #[test]
    fn parse_exec_flatpak_run_yields_no_exec() {
        let (dir, env_path) = make_fake_path("flatpak_run", &["flatpak", "run"]);
        let (exec, args) = parse_exec("flatpak run org.example.App", &env_path);
        assert!(exec.is_none(), "flatpak launcher must not surface a binary");
        assert!(args.is_empty(), "no argv should be returned for flatpak");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_exec_snap_run_yields_no_exec() {
        let (dir, env_path) = make_fake_path("snap_run", &["snap", "run"]);
        let (exec, args) = parse_exec("snap run firefox", &env_path);
        assert!(exec.is_none(), "snap launcher must not surface a binary");
        assert!(args.is_empty(), "no argv should be returned for snap");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_exec_env_skips_to_real_binary() {
        let (dir, env_path) = make_fake_path("env_skip", &["env", "myapp"]);
        let (exec, args) = parse_exec("env LANG=C myapp --foo", &env_path);
        let exec = exec.expect("env should be skipped to reach myapp");
        assert!(exec.ends_with("myapp"), "got {exec}");
        let arg_strs: Vec<&str> = args.iter().map(|a| a.as_ref()).collect();
        assert_eq!(arg_strs, vec!["myapp", "--foo"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn split_desktop_exec_preserves_quoted_profile_with_space() {
        let tokens = split_desktop_exec(
            r#"/usr/bin/brave-browser --profile-directory="Profile 1" --app-id=abcd1234 %U"#,
        );
        assert_eq!(
            tokens,
            vec![
                "/usr/bin/brave-browser",
                "--profile-directory=Profile 1",
                "--app-id=abcd1234",
                "%U"
            ]
        );
    }

    #[test]
    fn split_desktop_exec_handles_escaped_spaces_and_quotes() {
        let tokens = split_desktop_exec(r#""/opt/My App/bin" --title="Hello \"World\"" arg\ 1"#);
        assert_eq!(
            tokens,
            vec!["/opt/My App/bin", r#"--title=Hello "World""#, "arg 1"]
        );
    }
}
