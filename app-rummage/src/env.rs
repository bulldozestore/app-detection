use std::sync::{Arc, OnceLock};

pub(crate) fn path() -> &'static [Arc<str>] {
    static PATH: OnceLock<Vec<Arc<str>>> = OnceLock::new();

    PATH.get_or_init(|| {
        let path = std::env::var_os("PATH").unwrap_or_else(|| {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin".into()
        });
        path.to_string_lossy()
            .split(':')
            .map(|c| Arc::from(c))
            .collect::<Vec<_>>()
    })
    .as_slice()
}

pub(crate) fn xdg_data_dirs() -> &'static [Arc<str>] {
    static XDG_DATA_DIRS: OnceLock<Vec<Arc<str>>> = OnceLock::new();

    XDG_DATA_DIRS
        .get_or_init(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/home".into());
            let mut xdg_data_dirs = std::env::var_os("XDG_DATA_DIRS")
            .unwrap_or_else(|| {
                "/var/lib/flatpak/exports/share:/usr/local/share:/usr/share:/var/lib/snapd/desktop"
                    .into()
            })
            .to_string_lossy()
            .to_string();

            let mut res = xdg_data_dirs
                .split(':')
                .map(|c| Arc::from(c))
                .collect::<Vec<_>>();
            res.push(Arc::from(format!("{}/.local/share", home)));

            res
        })
        .as_slice()
}
