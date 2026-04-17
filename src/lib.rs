use std::{
    cell::RefCell,
    collections::HashMap,
    io::{self, BufRead, BufReader, Read},
    num::NonZeroU32,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    rc::Rc,
    sync::OnceLock,
};

use nix::errno::Errno;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};
use regex::Regex;

mod env;

// Adapted from Resources (src/utils/app.rs)
fn executable_exceptions() -> &'static HashMap<&'static str, &'static str> {
    static EXECUTABLE_EXCEPTIONS: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();

    EXECUTABLE_EXCEPTIONS.get_or_init(|| {
        HashMap::from([
            ("firefox-bin", "firefox"),
            ("oosplash", "libreoffice"),
            ("soffice.bin", "libreoffice"),
            ("resources-processes", "resources"),
            ("gnome-terminal-server", "gnome-terminal"),
            ("chrome", "google-chrome-stable"),
        ])
    })
}

fn app_id_replacement() -> &'static HashMap<&'static str, &'static str> {
    static APP_ID_REPLACEMENT: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();

    APP_ID_REPLACEMENT
        .get_or_init(|| HashMap::from([("gnome-system-monitor-kde", "org.gnome.SystemMonitor")]))
}

/// A running process
///
/// Used to identify running applications. ApplicationEntry's exec field is compared against the
/// process's executable path to determine if the process is an application.
pub trait Process {
    /// The process's PID
    fn pid(&self) -> NonZeroU32;
    /// The process's executable path
    ///
    /// It is expected that the path is canonical
    fn executable_path(&self) -> Option<PathBuf>;
    /// The process's name
    ///
    /// Essentially the name of the process as seen in `ps`
    fn name(&self) -> &str;
    /// The process's full argv as read from `/proc/<pid>/cmdline`
    ///
    /// Used to disambiguate processes that share an executable between multiple
    /// applications (e.g. Chromium-based PWAs, custom launcher shortcuts for the
    /// same binary with different args). Returning an empty slice disables argv
    /// disambiguation for this process; matching degrades to "binary path only",
    /// so processes in shared-binary buckets will be dropped rather than attributed
    /// arbitrarily.
    fn cmdline(&self) -> &[String] {
        &[]
    }
}

/// And data structure representing an application
///
/// It contains a subset of the fields from an XDG desktop entry file
#[derive(Clone, Debug)]
pub struct ApplicationEntry {
    /// The application's id
    ///
    /// The filename of the desktop entry file without the `.desktop` extension and is used
    /// to uniquely identify an application
    pub id: Rc<str>,
    /// The application's name
    ///
    /// The name that is displayed to the user in the application menu, taskbar, etc.
    pub name: Rc<str>,
    /// The application's executable
    ///
    /// The absolute path to the application's executable, obtained from the `Exec` field in
    /// the desktop entry file
    pub exec: Option<Rc<str>>,
    /// The application's argv as declared in the desktop entry
    ///
    /// Tokens of the `Exec=` line starting from the primary binary (launcher prefixes such
    /// as `flatpak`/`snap`/`env` are stripped).
    ///
    /// Used to tell apart applications that share an `exec` path. For example Chromium PWAs
    /// (distinguished by `--app-id=`/`--app=`) or user-made launcher shortcuts for the
    /// same binary with different args.
    pub exec_args: Vec<Rc<str>>,
    /// The application's icon
    ///
    /// If available, taken verbatim from the `Icon` field in the desktop entry file
    pub icon: Option<Rc<str>>,
}

/// Returns a map of all applications available to the current user
///
/// Reads all desktop entry files in `$XDG_DATA_DIRS` and `$HOME/.local/share/applications`
/// and returns a map of the applications found.
///
/// The result is cached per-thread and invalidated lazily through inotify: each call
/// drains pending events on the watched `applications/` directories and only re-scans
/// when a `.desktop` file was created, deleted, modified, or moved. The first call
/// from a given thread does the initial scan and sets up the watches.
pub fn installed_apps() -> HashMap<Rc<str>, ApplicationEntry> {
    APPS_CACHE.with(|cell| {
        let mut slot = cell.borrow_mut();

        if let Some(cache) = slot.as_mut() {
            let dirty = drain_inotify_events(cache);
            ensure_watches(cache, env::xdg_data_dirs());
            if dirty {
                cache.apps = installed_apps_impl(env::xdg_data_dirs(), env::path());
            }
            return cache.apps.clone();
        }

        let apps = installed_apps_impl(env::xdg_data_dirs(), env::path());
        match Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC) {
            Ok(inotify) => {
                let mut cache = AppsCache {
                    apps: apps.clone(),
                    inotify,
                    watched: HashMap::new(),
                };
                ensure_watches(&mut cache, env::xdg_data_dirs());
                *slot = Some(cache);
            }
            Err(e) => {
                log::warn!("inotify init failed ({e}); installed_apps() will not be cached");
            }
        }
        apps
    })
}

struct AppsCache {
    apps: HashMap<Rc<str>, ApplicationEntry>,
    inotify: Inotify,
    watched: HashMap<WatchDescriptor, PathBuf>,
}

thread_local! {
    static APPS_CACHE: RefCell<Option<AppsCache>> = RefCell::new(None);
}

fn drain_inotify_events(cache: &mut AppsCache) -> bool {
    let mut dirty = false;
    loop {
        match cache.inotify.read_events() {
            Ok(events) => {
                for ev in events {
                    if ev.mask.contains(AddWatchFlags::IN_Q_OVERFLOW) {
                        dirty = true;
                        continue;
                    }
                    if ev.mask.contains(AddWatchFlags::IN_IGNORED) {
                        cache.watched.remove(&ev.wd);
                        dirty = true;
                        continue;
                    }
                    if let Some(name) = ev.name.as_ref() {
                        if name.as_bytes().ends_with(b".desktop") {
                            dirty = true;
                        }
                    }
                }
            }
            Err(Errno::EAGAIN) => break,
            Err(e) => {
                log::warn!("inotify read_events failed ({e}); invalidating apps cache");
                dirty = true;
                break;
            }
        }
    }

    dirty
}

fn ensure_watches(cache: &mut AppsCache, xdg_data_dirs: &[String]) {
    const FLAGS: AddWatchFlags = AddWatchFlags::IN_CREATE
        .union(AddWatchFlags::IN_DELETE)
        .union(AddWatchFlags::IN_MODIFY)
        .union(AddWatchFlags::IN_MOVED_FROM)
        .union(AddWatchFlags::IN_MOVED_TO)
        .union(AddWatchFlags::IN_CLOSE_WRITE)
        .union(AddWatchFlags::IN_ONLYDIR);

    for dir in xdg_data_dirs {
        let path = Path::new(dir).join("applications");
        if !path.exists() {
            continue;
        }
        if cache.watched.values().any(|p| p == &path) {
            continue;
        }
        match cache.inotify.add_watch(&path, FLAGS) {
            Ok(wd) => {
                cache.watched.insert(wd, path);
            }
            Err(e) => {
                log::warn!("inotify add_watch failed for {}: {}", path.display(), e);
            }
        }
    }
}

/// Returns a list of running applications
///
/// Requires a list of available applications and a list of running processes. The list of available
/// applications can be obtained using `installed_apps`.
///
/// Returns a list of running applications along with the PIDs for each running app.
///
/// **Example:**
/// ```
/// use app_rummage::{installed_apps, running_apps};
/// # struct MyProcess { pid: std::num::NonZeroU32, exe: Option<std::rc::Rc<str>> }
/// # impl app_rummage::Process for MyProcess { fn pid(&self) -> std::num::NonZeroU32 { self.pid } fn executable_path(&self) -> Option<std::path::PathBuf> { self.exe.as_ref().map(|e| std::path::Path::new(e.as_ref()).to_owned()) } fn name(&self) -> &str { "" } }
/// # fn running_processes() -> Vec<MyProcess> { vec![] }
///
/// let available_apps = installed_apps();
/// let processes = running_processes();
/// let running_apps = running_apps(&available_apps, &processes);
/// for (app, pids) in running_apps {
///    println!("{}: {:?}", app.name, pids);
/// }
/// ```
pub fn running_apps<'a, P: Process + 'a>(
    available_applications: &'a HashMap<Rc<str>, ApplicationEntry>,
    processes: impl IntoIterator<Item = &'a P>,
) -> Vec<(&'a ApplicationEntry, Vec<NonZeroU32>)> {
    fn normalize_app_id(id: &str) -> &str {
        if let Some(real_id) = app_id_replacement().get(id) {
            *real_id
        } else {
            id
        }
    }

    let mut running_apps = running_xdg_conformant_apps(available_applications);

    let mut apps_by_proc = running_apps_by_process(available_applications, processes);
    for (app_id, (app, pids)) in apps_by_proc.drain() {
        let normalized_id = normalize_app_id(app_id.as_ref());
        if !running_apps.contains_key(normalized_id) {
            let key: Rc<str> = if normalized_id == app_id.as_ref() {
                app_id
            } else {
                Rc::from(normalized_id)
            };
            running_apps.insert(key, (app, pids));
        }
    }

    running_apps
        .values_mut()
        .map(|(app, pids)| (*app, std::mem::take(pids)))
        .collect()
}

fn installed_apps_impl(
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

fn parse_exec(exec: &str, env_path: &[String]) -> (Option<Rc<str>>, Vec<Rc<str>>) {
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

    const TRANSPARENT_LAUNCHERS: &[&str] = &[
        "distrobox",
        "distrobox-enter",
        "toolbx",
        "toolbx-enter",
        "toolbox",
        "toolbox-enter",
        "env",
    ];

    const OPAQUE_LAUNCHERS: &[&str] = &["flatpak", "snap"];

    let tokens: Vec<&str> = exec
        .split_ascii_whitespace()
        .map(|t| t.trim_matches('"'))
        .filter(|t| !t.is_empty())
        .collect();

    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];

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

        if OPAQUE_LAUNCHERS.contains(&file_name.as_ref()) {
            return (None, Vec::new());
        }

        if TRANSPARENT_LAUNCHERS.contains(&file_name.as_ref()) {
            i += 1;
            continue;
        }

        if CMDLINE_PROGRAMS.contains(&file_name.as_ref()) {
            return (None, Vec::new());
        }

        let exec_path = Rc::<str>::from(resolved.to_string_lossy().as_ref());
        let args: Vec<Rc<str>> = tokens[i..].iter().map(|t| Rc::<str>::from(*t)).collect();
        return (Some(exec_path), args);
    }

    (None, Vec::new())
}

fn find_pids_for_cgroup(cgroup_path: &Path) -> Vec<NonZeroU32> {
    fn find_pids_for_cgroup(cgroup_path: &Path, result: &mut Vec<NonZeroU32>) {
        let procs = cgroup_path.join("cgroup.procs");
        if let Ok(file) = std::fs::File::open(procs) {
            for line in BufReader::new(file).lines() {
                if let Ok(pid_str) = line.as_ref().map(|l| l.trim()) {
                    if let Ok(pid) = pid_str.parse::<u32>() {
                        if let Some(pid) = NonZeroU32::new(pid) {
                            result.push(pid);
                        }
                    }
                }
            }
        }

        let cgroup_entries = match cgroup_path.read_dir() {
            Ok(r) => r,
            Err(_) => {
                return;
            }
        };

        for entry in cgroup_entries.filter_map(|e| e.ok()) {
            if let Ok(kind) = entry.file_type() {
                if kind.is_dir() {
                    find_pids_for_cgroup(&entry.path(), result);
                }
            }
        }
    }

    let mut result = vec![];
    find_pids_for_cgroup(cgroup_path, &mut result);
    result.sort_unstable();
    result
}

fn app_id(path: &Path) -> Option<Rc<str>> {
    // https://systemd.io/DESKTOP_ENVIRONMENTS/#xdg-standardization-for-applications

    let dir_name = path.file_name()?.to_string_lossy();

    if dir_name.starts_with("snap.") {
        let mut app_id = String::new();

        // snaps cgroups names don't conform to the suggested XDG standard they, instead, look like:
        // snap.<appname1>.<appname2>-<UUID>.scope
        //
        // The app id is the concatenation of appname1 and appname2 separated by an underscore
        for part in dir_name.split('.').skip(1) {
            if part == "scope" {
                break;
            }

            if !app_id.is_empty() {
                app_id.push('_');
            }

            // Try to skip over the uuid part by counting the number of '-' characters
            // from the end of the part
            let mut uuid_pos = part.len();
            let mut counter = 0;
            for (i, c) in part.as_bytes().iter().enumerate().rev() {
                if *c == b'-' {
                    counter += 1;
                }

                if counter == 5 {
                    uuid_pos = i;
                    break;
                }
            }
            app_id.push_str(&part[..uuid_pos]);
        }

        Some(Rc::from(app_id))
    } else {
        // Matches the systemd/XDG unit naming scheme:
        //   app[s]-[<launcher>-]<id>[@<random>].{service,slice}
        //   app[s]-[<launcher>-]<id>-<random>.scope
        //   dbus-[<launcher>-]<id>[@<random>].service
        //   flatpak-[<launcher>-]<id>...
        // Based on ksysguard's cgroup parsing code
        static APP_UNIT_RE: OnceLock<Regex> = OnceLock::new();
        let re = APP_UNIT_RE.get_or_init(|| {
            Regex::new(
                r"^(?:apps|app|flatpak|dbus)-(?:[^-]*-)?(?:([^-]+)-[^-]*\.scope|([^@]+?)(?:@[^@]*)?\.(?:service|slice))$",
            )
            .expect("invalid cgroup app-unit regex")
        });

        let caps = re.captures(&dir_name)?;
        let raw = caps.get(1).or_else(|| caps.get(2))?.as_str();
        Some(Rc::from(unescape_cgroup_name(raw)))
    }
}

/// Decode systemd-style `\xZZ` byte escapes.
fn unescape_cgroup_name(s: &str) -> String {
    fn hex_digit(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }

    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'x') {
            if let (Some(h), Some(l)) = (
                bytes.get(i + 2).copied().and_then(hex_digit),
                bytes.get(i + 3).copied().and_then(hex_digit),
            ) {
                out.push((h << 4) | l);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn running_xdg_conformant_apps(
    available_apps: &HashMap<Rc<str>, ApplicationEntry>,
) -> HashMap<Rc<str>, (&ApplicationEntry, Vec<NonZeroU32>)> {
    // We only show running apps for the current user
    let uid = nix::unistd::getuid();
    let app_slice_dir =
        format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice");
    let app_slice_dir = match Path::new(&app_slice_dir).read_dir() {
        Ok(r) => r,
        Err(e) => {
            log::warn!(
                "Error reading cgroup information from {}: {}",
                app_slice_dir,
                e
            );
            return HashMap::new();
        }
    };

    let mut result: HashMap<Rc<str>, (&ApplicationEntry, Vec<NonZeroU32>)> = HashMap::new();
    result.reserve(available_apps.len());

    for entry in app_slice_dir.filter_map(|e| e.ok()).filter(|e| {
        let file_name = e.file_name();
        let file_name = file_name.as_bytes();
        file_name.ends_with(b".slice")
            || file_name.ends_with(b".scope")
            || file_name.ends_with(b".service")
    }) {
        let path = entry.path();

        if let Some(app_id) = app_id(&path) {
            let mut pids = find_pids_for_cgroup(&path);
            if !pids.is_empty() {
                if let Some(app) = available_apps.get(&app_id) {
                    if let Some((_, existing_pids)) = result.get_mut(&app.id) {
                        existing_pids.extend(pids);
                        existing_pids.sort_unstable();
                    } else {
                        pids.sort_unstable();
                        result.insert(app.id.clone(), (app, pids));
                    }
                }
            }
        }
    }

    result
}

fn running_apps_by_process<'a, P: Process + 'a>(
    available_apps: &'a HashMap<Rc<str>, ApplicationEntry>,
    processes: impl IntoIterator<Item = &'a P>,
) -> HashMap<Rc<str>, (&'a ApplicationEntry, Vec<NonZeroU32>)> {
    fn attribute<'a>(
        result: &mut HashMap<Rc<str>, (&'a ApplicationEntry, Vec<NonZeroU32>)>,
        app: &'a ApplicationEntry,
        pid: NonZeroU32,
    ) {
        match result.get_mut(&app.id) {
            Some((_, pids)) => {
                pids.push(pid);
                pids.sort_unstable();
            }
            None => {
                result.insert(app.id.clone(), (app, vec![pid]));
            }
        }
    }

    let mut apps_by_exec: HashMap<&Path, Vec<&ApplicationEntry>> = HashMap::new();
    let mut apps_by_exec_basename: HashMap<&str, Vec<&ApplicationEntry>> = HashMap::new();

    for app in available_apps.values() {
        if let Some(exec) = app.exec.as_ref() {
            let exec = Path::new(exec.as_ref());
            apps_by_exec
                .entry(exec)
                .or_default()
                .push(app);

            if let Some(name) = exec
                .file_name()
                .and_then(|n| n.to_str())
            {
                apps_by_exec_basename.entry(name).or_default().push(app);
            }
        }
    }

    let mut result: HashMap<Rc<str>, (&ApplicationEntry, Vec<NonZeroU32>)> = HashMap::new();
    result.reserve(available_apps.len());

    for process in processes.into_iter() {
        let proc_exec = if let Some(exe) = process.executable_path() {
            exe
        } else {
            env::path()
                .iter()
                .find_map(|dir| {
                    let mut path = Path::new(dir).join(process.name());
                    if !path.exists() {
                        if let Some(alternate) = executable_exceptions().get(process.name()) {
                            path = Path::new(dir).join(alternate);
                        }
                    }
                    if path.exists() {
                        path.canonicalize().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or_default()
        };

        if proc_exec.as_os_str().is_empty() {
            continue;
        }

        if let Some(bucket) = apps_by_exec.get(proc_exec.as_path()) {
            let matched = if bucket.len() == 1 {
                Some(bucket[0])
            } else {
                argv_disambiguate(bucket, process.cmdline())
            };
            if let Some(app) = matched {
                attribute(&mut result, app, process.pid());
            }
            continue;
        }

        // Direct exe-path miss. Try the basename-keyed `executable_exceptions` table:
        // some apps run under a binary name that differs from the one their desktop
        // entry advertises (e.g. `gnome-terminal-server` is owned by `gnome-terminal`).
        let Some(basename) = proc_exec.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(replacement) = executable_exceptions().get(basename) else {
            continue;
        };
        let Some(bucket) = apps_by_exec_basename.get(*replacement) else {
            continue;
        };
        let matched = if bucket.len() == 1 {
            Some(bucket[0])
        } else {
            argv_disambiguate(bucket, process.cmdline())
        };
        if let Some(app) = matched {
            attribute(&mut result, app, process.pid());
        }
    }

    result
}

/// Picks the unique app in `candidates` whose declared `Exec=` argv is most specifically
/// a subset of the running process's `cmdline`.
///
/// Matching rule: every token in `app.exec_args` (except skipping two-char field codes
/// like `%U`, `%F`, `%i`) must appear somewhere in `cmdline`. The candidate
/// with the highest number of required tokens wins. True ties (same required-token count,
/// both subsets) drop the process since apps cannot be told apart.
fn argv_disambiguate<'a>(
    candidates: &[&'a ApplicationEntry],
    cmdline: &[String],
) -> Option<&'a ApplicationEntry> {
    fn is_field_code(token: &str) -> bool {
        let bytes = token.as_bytes();
        bytes.len() == 2 && bytes[0] == b'%'
    }

    let mut best: Option<(&ApplicationEntry, usize)> = None;
    let mut tied = false;

    for app in candidates {
        let required: Vec<&str> = app
            .exec_args
            .iter()
            .skip(1)
            .map(|t| t.as_ref())
            .filter(|t| !is_field_code(t))
            .collect();

        if !required.iter().all(|t| cmdline.iter().any(|c| c == t)) {
            continue;
        }

        let score = required.len();
        match best {
            None => {
                best = Some((app, score));
                tied = false;
            }
            Some((_, current)) if score > current => {
                best = Some((app, score));
                tied = false;
            }
            Some((_, current)) if score == current => {
                tied = true;
            }
            Some(_) => {}
        }
    }

    if tied {
        None
    } else {
        best.map(|(app, _)| app)
    }
}

#[cfg(test)]
mod tests {
    use crate::env;

    use super::*;

    fn id_of(unit: &str) -> Option<String> {
        app_id(Path::new(unit)).map(|rc| rc.as_ref().to_owned())
    }

    // App ID parsing tests. These are mostly based on the test vectors in libksysguard's cgroup test.

    #[test]
    fn app_id_ksysguard_vectors() {
        // Straight port of libksysguard's autotests/cgrouptest.cpp test vectors.
        assert_eq!(
            id_of("app-gnome-org.gnome.Evince@12345.service").as_deref(),
            Some("org.gnome.Evince"),
        );
        assert_eq!(
            id_of("app-flatpak-org.telegram.desktop@12345.service").as_deref(),
            Some("org.telegram.desktop"),
        );
        assert_eq!(
            id_of("app-org.kde.okular@12345.service").as_deref(),
            Some("org.kde.okular"),
        );
        assert_eq!(
            id_of("app-KDE-org.kde.okular.service").as_deref(),
            Some("org.kde.okular"),
        );
        assert_eq!(
            id_of("app-org.kde.amarok.service").as_deref(),
            Some("org.kde.amarok"),
        );
        assert_eq!(
            id_of("app-gnome-org.gnome.Evince-12345.scope").as_deref(),
            Some("org.gnome.Evince"),
        );
        assert_eq!(
            id_of("app-org.gnome.Evince-12345.scope").as_deref(),
            Some("org.gnome.Evince"),
        );
        assert_eq!(
            id_of("dbus-:1.2-org.kde.kdeconnect@0.service").as_deref(),
            Some("org.kde.kdeconnect"),
        );
    }

    #[test]
    fn app_id_autostart_service() {
        // The autostart case from libksysguard: the `@autostart` part is just a random-id slot.
        assert_eq!(
            id_of("app-org.kde.korgac@autostart.service").as_deref(),
            Some("org.kde.korgac"),
        );
    }

    #[test]
    fn app_id_slice_suffix() {
        // GNOME Terminal and similar apps live in their own .slice rather than a .scope/.service.
        assert_eq!(
            id_of("app-org.gnome.Terminal@12345.slice").as_deref(),
            Some("org.gnome.Terminal"),
        );
        assert_eq!(
            id_of("app-org.gnome.Terminal.slice").as_deref(),
            Some("org.gnome.Terminal"),
        );
    }

    #[test]
    fn app_id_dash_escape() {
        // Desktop IDs containing a literal `-` are escaped by systemd as \x2d.
        assert_eq!(
            id_of("app-org.foo\\x2dbar-12345.scope").as_deref(),
            Some("org.foo-bar"),
        );
        assert_eq!(
            id_of("app-org.foo\\x2dbar.service").as_deref(),
            Some("org.foo-bar"),
        );
        assert_eq!(
            id_of("app-gnome-org.foo\\x2dbar-12345.scope").as_deref(),
            Some("org.foo-bar"),
        );
    }

    #[test]
    fn app_id_apps_prefix() {
        // The spec historically used `apps-` before switching to `app-`.
        assert_eq!(
            id_of("apps-org.kde.okular.service").as_deref(),
            Some("org.kde.okular"),
        );
    }

    #[test]
    fn app_id_rejects_non_application_units() {
        assert_eq!(id_of("user.slice"), None);
        assert_eq!(id_of("session.slice"), None);
        assert_eq!(id_of("background.slice"), None);
        assert_eq!(id_of("dbus.service"), None);
        assert_eq!(id_of("random-thing.scope"), None);
        assert_eq!(id_of(""), None);
    }

    #[test]
    fn unescape_known_chars() {
        assert_eq!(unescape_cgroup_name("org.foo\\x2dbar"), "org.foo-bar");
        assert_eq!(unescape_cgroup_name("hello\\x20world"), "hello world");
        assert_eq!(unescape_cgroup_name("\\x40.service"), "@.service");
        assert_eq!(unescape_cgroup_name("a\\x2db\\x2dc"), "a-b-c");
    }

    #[test]
    fn unescape_case_insensitive_hex() {
        assert_eq!(unescape_cgroup_name("\\x41\\x42"), "AB");
        assert_eq!(unescape_cgroup_name("\\x2D"), "-");
        assert_eq!(unescape_cgroup_name("\\x2d"), "-");
    }

    #[test]
    fn unescape_multibyte_utf8() {
        // é = U+00E9, UTF-8 = 0xC3 0xA9
        assert_eq!(unescape_cgroup_name("\\xc3\\xa9"), "é");
        // 中 = U+4E2D, UTF-8 = 0xE4 0xB8 0xAD
        assert_eq!(unescape_cgroup_name("\\xe4\\xb8\\xad"), "中");
        assert_eq!(unescape_cgroup_name("caf\\xc3\\xa9"), "café");
    }

    #[test]
    fn unescape_invalid_escape_left_literal() {
        // Non-hex digit: keep the `\` literal and move on.
        assert_eq!(unescape_cgroup_name("\\xzz"), "\\xzz");
        assert_eq!(unescape_cgroup_name("\\x2"), "\\x2");
        assert_eq!(unescape_cgroup_name("\\x"), "\\x");
        // Lone backslash.
        assert_eq!(unescape_cgroup_name("foo\\bar"), "foo\\bar");
    }

    #[test]
    fn unescape_invalid_utf8_falls_back() {
        // 0xFF alone is not a valid UTF-8 start byte: return input unchanged.
        assert_eq!(unescape_cgroup_name("\\xff"), "\\xff");
    }

    #[test]
    fn unescape_empty_and_plain() {
        assert_eq!(unescape_cgroup_name(""), "");
        assert_eq!(unescape_cgroup_name("org.kde.okular"), "org.kde.okular");
    }

    #[test]
    fn app_id_unescapes_non_dash() {
        assert_eq!(id_of("app-foo\\x20bar.service").as_deref(), Some("foo bar"),);
        assert_eq!(
            id_of("app-org.foo\\x40bar@12345.service").as_deref(),
            Some("org.foo@bar"),
        );
    }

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
    fn app_id_snap_unchanged() {
        assert_eq!(
            id_of("snap.firefox.firefox.scope").as_deref(),
            Some("firefox_firefox"),
        );
    }

    #[test]
    fn test_available_applications() {
        let result = installed_apps_impl(env::xdg_data_dirs(), env::path());
        dbg!(&result);
    }

    #[test]
    fn test_find_pids_for_cgroup() {
        let result = find_pids_for_cgroup(Path::new("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Terminal.slice"));
        dbg!(&result);
    }

    #[test]
    fn test_running_applications_xdg() {
        let available_apps = installed_apps();
        let result = running_xdg_conformant_apps(&available_apps);
        dbg!(&result);
    }

    #[test]
    fn test_running_applications_process() {
        #[derive(Debug)]
        struct MyProcess {
            pid: NonZeroU32,
            name: Rc<str>,
            exe: Option<Rc<str>>,
        }

        impl Process for MyProcess {
            fn pid(&self) -> NonZeroU32 {
                self.pid
            }

            fn executable_path(&self) -> Option<PathBuf> {
                self.exe.as_ref().map(|e| Path::new(e.as_ref()).to_owned())
            }

            fn name(&self) -> &str {
                self.name.as_ref()
            }
        }

        fn running_processes() -> Vec<MyProcess> {
            let mut result = vec![];

            let readdir = match Path::new("/proc").read_dir() {
                Ok(r) => r,
                Err(_) => {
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
                    if let Ok(bin_path) =
                        std::fs::read_link(&bin_path).and_then(|p| p.canonicalize())
                    {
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
                    if let Ok(name) = std::fs::read_to_string(&proc_name) {
                        result.push(MyProcess {
                            pid,
                            exe: Some(exe),
                            name: Rc::from(name.trim()),
                        });
                    }
                }
            }

            result
        }

        let available_apps = installed_apps();
        let processes = running_processes();
        let result = running_apps_by_process(&available_apps, &processes);
        dbg!(&result);
    }

    fn make_fake_path(test_name: &str, names: &[&str]) -> (PathBuf, Vec<String>) {
        let dir = std::env::temp_dir().join(format!(
            "app_rummage_{}_{}",
            test_name,
            std::process::id()
        ));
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

    #[test]
    fn cache_invalidates_on_desktop_file_change() {
        // Build a cache rooted at a temp xdg_data_dir, write a desktop file, observe
        // the cache picks it up; then modify it and observe the cache reports dirty
        // through the inotify-event drain.
        let test_root = std::env::temp_dir().join(format!(
            "app_rummage_cache_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&test_root);
        let apps_dir = test_root.join("applications");
        std::fs::create_dir_all(&apps_dir).unwrap();

        let dirs = vec![test_root.to_string_lossy().into_owned()];

        let inotify =
            Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC).unwrap();
        let initial = installed_apps_impl(&dirs, &[]);
        let mut cache = AppsCache {
            apps: initial,
            inotify,
            watched: HashMap::new(),
        };
        ensure_watches(&mut cache, &dirs);
        assert_eq!(cache.watched.len(), 1, "should have watched applications/");
        assert!(cache.apps.is_empty(), "no desktop files yet");

        // Create a desktop file. This must produce a CREATE (and CLOSE_WRITE) event
        // for `*.desktop`, which drain_inotify_events should classify as dirty.
        let desktop_path = apps_dir.join("org.example.New.desktop");
        std::fs::write(
            &desktop_path,
            "[Desktop Entry]\nType=Application\nName=New\nExec=/usr/bin/true\n",
        )
        .unwrap();

        assert!(
            drain_inotify_events(&mut cache),
            "creating a .desktop file must dirty the cache",
        );

        // Re-scan and confirm the new entry shows up.
        cache.apps = installed_apps_impl(&dirs, &[]);
        assert!(cache.apps.contains_key("org.example.New"));

        // A change to a non-`.desktop` sibling must NOT dirty the cache.
        std::fs::write(apps_dir.join("README.txt"), b"ignore me").unwrap();
        assert!(
            !drain_inotify_events(&mut cache),
            "non-.desktop file changes must not dirty the cache",
        );

        let _ = std::fs::remove_dir_all(&test_root);
    }

    #[test]
    fn running_apps_by_process_uses_executable_exceptions() {
        #[derive(Debug)]
        struct MyProcess {
            pid: NonZeroU32,
            name: Rc<str>,
            exe: PathBuf,
        }

        impl Process for MyProcess {
            fn pid(&self) -> NonZeroU32 {
                self.pid
            }
            fn executable_path(&self) -> Option<PathBuf> {
                Some(self.exe.clone())
            }
            fn name(&self) -> &str {
                self.name.as_ref()
            }
        }

        let mut available_apps: HashMap<Rc<str>, ApplicationEntry> = HashMap::new();
        let id: Rc<str> = Rc::from("org.gnome.Terminal");
        available_apps.insert(
            id.clone(),
            ApplicationEntry {
                id: id.clone(),
                name: Rc::from("Terminal"),
                exec: Some(Rc::from("/usr/bin/gnome-terminal")),
                exec_args: Vec::new(),
                icon: None,
            },
        );

        let processes = vec![MyProcess {
            pid: NonZeroU32::new(4242).unwrap(),
            name: Rc::from("gnome-terminal-"),
            exe: PathBuf::from("/usr/bin/gnome-terminal-server"),
        }];

        let result = running_apps_by_process(&available_apps, &processes);
        let (_, pids) = result
            .get("org.gnome.Terminal")
            .expect("gnome-terminal-server must be attributed via executable_exceptions");
        assert_eq!(pids, &vec![NonZeroU32::new(4242).unwrap()]);
    }
}
