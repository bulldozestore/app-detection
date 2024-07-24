use std::{
    io::{self, Read},
    path::Path,
    sync::Arc,
};

mod env;

pub fn installed_apps() -> () {
    for dir in env::xdg_data_dirs() {
        let dir = Path::new(dir.as_ref());
        let dir = dir.join("applications");
        if dir.exists() {
            for entry in dir.read_dir().unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path
                    .extension()
                    .map(|ext| ext == "desktop")
                    .unwrap_or(false)
                {}
            }
        }
    }
}

fn bla(path: &Path, buffer: &mut String) -> io::Result<()> {
    buffer.clear();
    std::fs::File::options()
        .read(true)
        .open(path)?
        .read_to_string(buffer)?;

    let desktop_file_content = buffer.split('\n');
    let mut name = None;
    let mut exec = None;
    let mut icon = None;
    let mut desktop_entry_group_found = false;
    for line in desktop_file_content {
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
        result.insert(
            Arc::from(
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .trim_end_matches(".desktop"),
            ),
            App {
                name: Arc::from(name),
                pid: None,
                exec: sanitize_exec(exec),
                icon: icon.map(|i| Arc::from(i)),
            },
        );
    }
}

#[cfg(test)]
mod tests {}
