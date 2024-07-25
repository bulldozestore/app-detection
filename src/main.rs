use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use eframe::egui;
use lazy_static::lazy_static;
use path_clean::PathClean;

lazy_static! {
    static ref PATH: Vec<Arc<str>> = {
        let path = std::env::var_os("PATH").unwrap_or_else(|| {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin".into()
        });
        path.to_string_lossy()
            .split(':')
            .map(|c| Arc::from(c))
            .collect::<Vec<_>>()
    };
}

fn find_pid_for_cgroup(cgroup_path: &Path) -> Option<u32> {
    let procs = cgroup_path.join("cgroup.procs");
    if let Ok(file) = std::fs::File::open(procs) {
        for line in BufReader::new(file).lines() {
            if let Ok(pid_str) = line {
                if let Ok(pid) = pid_str.parse::<u32>() {
                    return Some(pid);
                }
            }
        }
    }

    None
}

fn extract_app_id_and_pid(dir_name: &[u8], path: &Path) -> (Option<String>, Option<u32>) {
    let mut extension_pos = dir_name.len();
    for (i, c) in dir_name.iter().enumerate().rev() {
        if *c == b'.' {
            extension_pos = i;
            break;
        }
    }
    let extension = unsafe { std::str::from_utf8_unchecked(&dir_name[extension_pos..]) };

    let mut app_id: Option<&str> = None;
    for part in dir_name
        .split(|c| *c == b'-')
        .skip(1)
        .filter(|p| !p.is_empty())
    {
        let part = unsafe { std::str::from_utf8_unchecked(part) };

        if app_id.is_some() && part.ends_with(extension) {
            break;
        }

        app_id = Some(part.trim_end_matches(extension));
    }

    fn extract_pid_from_cgroup_procs(dir: &Path) -> Option<u32> {
        let mut pid = find_pid_for_cgroup(dir);

        let readdir = match dir.read_dir() {
            Ok(r) => r,
            Err(_) => {
                return pid;
            }
        };
        for dir in readdir
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().ok().map(|t| t.is_dir()).unwrap_or(false))
        {
            if let Some(p) = extract_pid_from_cgroup_procs(&dir.path()) {
                if p < pid.unwrap_or(u32::MAX) {
                    pid = Some(p);
                }
            }
        }

        pid
    }

    let app_id = app_id.map(|s| s.replace("\\x2d", "-"));
    return (app_id, extract_pid_from_cgroup_procs(path));
}

fn extract_snap_app_id_and_pid(name: &[u8], path: &Path) -> (Option<String>, Option<u32>) {
    let mut app_id = "".to_owned();
    app_id.reserve(name.len());

    // snaps cgroups have the following format:
    // snap.<appname1>.<appname2>-61279203-58c5-47f0-90c4-9b5409d363eb.scope
    // We want to extract the two appnames and contatenate them using an underscore
    for part in name.split(|c| *c == b'.').skip(1) {
        if part == b"scope" {
            break;
        }

        if !app_id.is_empty() {
            app_id.push('_');
        }

        // Try to skip over the uuid part by counting the number of '-' characters
        // from the end of the part
        let mut uuid_pos = part.len();
        let mut counter = 0;
        for (i, c) in part.iter().enumerate().rev() {
            if *c == b'-' {
                counter += 1;
            }

            if counter == 5 {
                uuid_pos = i;
                break;
            }
        }
        app_id.push_str(unsafe { std::str::from_utf8_unchecked(&part[..uuid_pos]) });
    }

    let pid = find_pid_for_cgroup(path);

    (
        if app_id.is_empty() {
            None
        } else {
            Some(app_id)
        },
        pid,
    )
}

#[derive(Debug)]
struct Process {
    pid: u32,
    name: Arc<str>,
    exe: Arc<str>,
}

fn running_processes() -> Vec<Process> {
    let mut result = vec![];

    let readdir = match Path::new("/proc").read_dir() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error reading /proc: {}", e);
            return vec![];
        }
    };

    for entry in readdir.filter_map(|e| e.ok()) {
        let path = entry.path();
        let mut exe = Arc::<str>::from("");
        if let Some(pid) = path
            .file_name()
            .and_then(|f| f.to_str())
            .and_then(|f| f.parse().ok())
        {
            let bin_path = path.join("exe");
            if let Ok(bin_path) = std::fs::read_link(&bin_path).map(|p| p.clean()) {
                if bin_path.exists() {
                    exe = Arc::from(bin_path.to_string_lossy());
                }
            } else {
                if let Some(bin_path) = std::fs::read_to_string(path.join("cmdline"))
                    .ok()
                    .and_then(|s| match s.split('\0').next() {
                        Some("") => None,
                        Some(s) => Some(s.to_owned()),
                        None => None,
                    })
                    .map(|s| Path::new(&s).to_owned().clean())
                {
                    if bin_path.exists() && bin_path.is_file() && bin_path.is_absolute() {
                        exe = Arc::from(bin_path.to_string_lossy());
                    }
                }
            }

            let proc_name = path.join("comm");
            if let Ok(proc_name) = std::fs::read_to_string(&proc_name) {
                result.push(Process {
                    pid,
                    name: Arc::from(proc_name.trim()),
                    exe,
                });
            }
        }
    }

    result
}

fn running_apps() -> Vec<App> {
    let mut installed_apps = installed_apps();
    let running_processes = running_processes();

    let mut result = vec![];

    // We only show running apps for the current user
    let uid = nix::unistd::getuid();
    let readdir = match Path::new(&format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice"
    ))
    .read_dir()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error reading cgroup: {}", e);
            return vec![];
        }
    };

    for entry in readdir.filter_map(|e| e.ok()) {
        let path = entry.path();

        let file_name = entry.file_name();
        let file_name = file_name.as_bytes();

        if file_name.starts_with(b"app-") {
            let (app_id, pid) = extract_app_id_and_pid(file_name, &path);
            if let Some(mut app) = installed_apps.remove(app_id.unwrap_or_default().as_str()) {
                println!(
                    "Found app from cgroup {:?}: {:?}",
                    std::str::from_utf8(file_name),
                    app
                );
                app.pid = pid;
                result.push(app);
            }
        }

        if file_name.starts_with(b"snap.") {
            let (app_id, pid) = extract_snap_app_id_and_pid(file_name, &path);
            if let Some(mut app) = installed_apps.remove(app_id.unwrap_or_default().as_str()) {
                println!(
                    "Found snap app from cgroup {:?}: {:?}",
                    std::str::from_utf8(file_name),
                    app
                );
                app.pid = pid;
                result.push(app);
            }
        }
    }

    for process in running_processes {
        if let Some(app_id) = installed_apps
            .values()
            .find(|app| app.exec.as_ref().map(|e| e.as_ref()) == Some(process.exe.as_ref()))
            .map(|app| app.id.clone())
        {
            let mut app = installed_apps.remove(&app_id).unwrap();
            if result.iter().find(|a| a.pid == Some(process.pid)).is_some() {
                continue;
            }

            println!("Found app from process {:?}: {:?}", process, app_id);
            app.pid = Some(process.pid);
            result.push(app);
        }
    }

    result
}

fn sanitize_exec(exec: &str) -> Option<Arc<str>> {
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
        .map(|item| {
            let path = Path::new(item);
            return if path.is_absolute() {
                Some(path.to_owned())
            } else {
                for dir in PATH.iter() {
                    let path = Path::new(dir.as_ref()).join(item);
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

        return Some(Arc::from(cmd.to_string_lossy()));
    }

    None
}

#[derive(Clone, Debug)]
struct App {
    id: Arc<str>,
    name: Arc<str>,
    exec: Option<Arc<str>>,
    pid: Option<u32>,
    icon: Option<Arc<str>>,
}

fn installed_apps() -> HashMap<Arc<str>, App> {
    let mut result = HashMap::new();

    let home = std::env::var("HOME").unwrap_or_else(|_| "/home".into());
    let mut xdg_data_dirs = std::env::var_os("XDG_DATA_DIRS")
        .unwrap_or_else(|| {
            "/var/lib/flatpak/exports/share:/usr/local/share:/usr/share:/var/lib/snapd/desktop"
                .into()
        })
        .to_string_lossy()
        .to_string();
    xdg_data_dirs.push_str(format!(":{home}/.local/share").as_str());

    for dir in xdg_data_dirs.split(':') {
        let dir = Path::new(dir);
        let dir = dir.join("applications");
        if dir.exists() {
            for entry in dir.read_dir().unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path
                    .extension()
                    .map(|ext| ext == "desktop")
                    .unwrap_or(false)
                {
                    let file = std::fs::read_to_string(&path).unwrap();
                    let file = file.split('\n');
                    let mut name = None;
                    let mut exec = None;
                    let mut icon = None;
                    let mut desktop_entry_group_found = false;
                    for line in file {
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
                        let app_id = Arc::<str>::from(
                            path.file_name()
                                .unwrap()
                                .to_string_lossy()
                                .trim_end_matches(".desktop"),
                        );
                        result.insert(
                            app_id.clone(),
                            App {
                                id: app_id,
                                name: Arc::from(name),
                                pid: None,
                                exec: sanitize_exec(exec),
                                icon: icon.map(|i| Arc::from(i)),
                            },
                        );
                    }
                }
            }
        }
    }

    result
}

#[derive(Default)]
struct AppDemo;

impl AppDemo {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        egui_extras::install_image_loaders(&cc.egui_ctx);
        Self
    }
}

impl eframe::App for AppDemo {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let running_apps = running_apps();
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Running apps");

            ui.vertical(|ui| {
                for app in &running_apps {
                    ui.horizontal(|ui| {
                        if let Some(icon) = &app.icon {
                            if !Path::new(icon.as_ref()).is_absolute() {
                                let icon_native = format!(
                                    "/usr/share/icons/hicolor/scalable/apps/{}.svg",
                                    icon.as_ref()
                                );

                                if Path::new(&icon_native).exists() {
                                    ui.image(format!("file://{icon_native}"));
                                } else {
                                    let icon_fp = format!(
                                        "/var/lib/flatpak/exports/share/icons/hicolor/scalable/apps/{}.svg",
                                        icon.as_ref()
                                    );
                                    if Path::new(&icon_fp).exists() {
                                        ui.image(format!("file://{icon_fp}"));
                                    } else {
                                        let icon = icon.as_ref();
                                        let icon_snap = format!("/snap/{icon}/current/usr/share/icons/hicolor/scalable/apps/{icon}.svg");
                                        if Path::new(&icon_snap).exists() {
                                            ui.image(format!("file://{icon_snap}"));
                                        } else {
                                            let icon_snap = icon_snap.replace(".svg", ".svgz");
                                            if Path::new(&icon_snap).exists() {
                                                ui.image(format!("file://{icon_snap}"));
                                            } else {
                                                let icon_snap = icon_snap.replace("/usr/share/", "/share/");
                                                if Path::new(&icon_snap).exists() {
                                                    ui.image(format!("file://{icon_snap}"));
                                                } else {
                                                    let icon_snap = icon_snap.replace(".svgz", ".svg");
                                                    if Path::new(&icon_snap).exists() {
                                                        ui.image(format!("file://{icon_snap}"));
                                                    } else {
                                                        ui.image(format!("file://{icon}"));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            } else {
                                ui.image(format!("file://{}", icon.as_ref()));
                            }
                        }
                        ui.label(app.name.as_ref());
                        ui.label(format!("({:?})", app.exec.as_ref()));
                        ui.label(format!("{:?}", app.pid));
                    });
                }
            });

            let ctx = ctx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(1));
                ctx.request_repaint();
            })
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "App detection demo",
        options,
        Box::new(|cc| Ok(Box::new(AppDemo::new(cc)))),
    )
}
