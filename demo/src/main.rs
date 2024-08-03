use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use eframe::egui;

use app_rummage::{ApplicationEntry, Process};

#[derive(Debug)]
struct MyProcess {
    pid: NonZeroU32,
    exe: Option<Rc<str>>,
}

impl Process for MyProcess {
    fn pid(&self) -> NonZeroU32 {
        self.pid
    }

    fn executable(&self) -> Option<PathBuf> {
        self.exe.as_ref().map(|e| Path::new(e.as_ref()).to_owned())
    }
}

fn running_processes() -> Vec<MyProcess> {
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
        let mut exe = Rc::<str>::from("");
        if let Some(pid) = path
            .file_name()
            .and_then(|f| f.to_str())
            .and_then(|f| f.parse().ok())
        {
            let bin_path = path.join("exe");
            if let Ok(bin_path) = std::fs::read_link(&bin_path).and_then(|p| p.canonicalize()) {
                if bin_path.exists() {
                    exe = Rc::from(bin_path.to_string_lossy());
                }
            } else {
                if let Some(bin_path) = std::fs::read_to_string(path.join("cmdline"))
                    .ok()
                    .and_then(|s| match s.split('\0').next() {
                        Some("") => None,
                        Some(s) => Some(s.to_owned()),
                        None => None,
                    })
                    .map(|s| Path::new(&s).to_owned())
                    .and_then(|p| p.canonicalize().ok())
                {
                    if bin_path.exists() && bin_path.is_file() && bin_path.is_absolute() {
                        exe = Rc::from(bin_path.to_string_lossy());
                    }
                }
            }

            let proc_name = path.join("comm");
            if let Ok(_proc_name) = std::fs::read_to_string(&proc_name) {
                result.push(MyProcess {
                    pid,
                    exe: Some(exe),
                });
            }
        }
    }

    result
}

#[derive(Default)]
struct AppDemo {
    installed_apps: HashMap<Rc<str>, ApplicationEntry>,
}

impl AppDemo {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        egui_extras::install_image_loaders(&cc.egui_ctx);
        Self {
            installed_apps: app_rummage::installed_apps(),
        }
    }
}

impl eframe::App for AppDemo {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let processes = running_processes();
        let mut running_apps = app_rummage::running_apps(&self.installed_apps, &processes);
        running_apps.sort_unstable_by(|(app1, _), (app2, _)| (*app1).name.cmp(&(*app2).name));
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Running apps");

            ui.vertical(|ui| {
                for (app, pids) in &running_apps {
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
                        ui.label(format!("{:?}", pids.first()));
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
