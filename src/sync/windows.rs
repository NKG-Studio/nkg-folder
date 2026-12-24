use anyhow::{Result, ensure};
use egui::{Context, IconData};
use std::{io::ErrorKind, path::Path, sync::mpsc};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use winreg::{RegKey, enums::HKEY_CURRENT_USER};

pub enum Action {
    Open,
    Sync,
    Pause,
    Quit,
}

pub struct Tray {
    pub actions: mpsc::Receiver<Action>,
    icon: TrayIcon,
    sync: MenuItem,
    pause: MenuItem,
    status: &'static str,
    enabled: (bool, bool),
}

impl Tray {
    pub fn new(ctx: &Context, icon: &IconData) -> Result<Self> {
        let open = MenuItem::with_id("open", "打开 NKG Virtual Folder", true, None);
        let sync = MenuItem::with_id("sync", "立即同步", false, None);
        let pause = MenuItem::with_id("pause", "暂停自动同步", false, None);
        let quit = MenuItem::with_id("quit", "退出", true, None);
        let menu = Menu::with_items(&[
            &open,
            &sync,
            &pause,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("NKG Virtual Folder")
            .with_icon(Icon::from_rgba(icon.rgba.clone(), icon.width, icon.height)?)
            .build()?;
        let (tx, actions) = mpsc::channel();
        let context = ctx.clone();
        let opener = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                let _ = opener.send(Action::Open);
                context.request_repaint();
            }
        }));
        let context = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let action = match event.id.0.as_str() {
                "open" => Action::Open,
                "sync" => Action::Sync,
                "pause" => Action::Pause,
                "quit" => Action::Quit,
                _ => return,
            };
            let _ = tx.send(action);
            context.request_repaint();
        }));
        Ok(Self {
            actions,
            icon,
            sync,
            pause,
            status: "",
            enabled: (false, false),
        })
    }

    pub fn update(&mut self, status: &'static str, can_sync: bool, can_pause: bool) {
        if self.status != status {
            self.status = status;
            let _ = self
                .icon
                .set_tooltip(Some(format!("NKG Virtual Folder · {status}")));
        }
        if self.enabled != (can_sync, can_pause) {
            self.enabled = (can_sync, can_pause);
            self.sync.set_enabled(can_sync);
            self.pause.set_enabled(can_pause);
        }
    }
}

pub fn launch_keepass(database: Option<&Path>) -> Result<()> {
    // Never search the sync directory or PATH for a password manager.
    let local = crate::local_app_data().map_err(anyhow::Error::msg)?;
    let exe = std::iter::once(local.join(r"Programs\KeePass\KeePass.exe"))
        .chain(
            ["ProgramFiles", "ProgramFiles(x86)"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(|dir| Path::new(&dir).join(r"KeePass Password Safe 2\KeePass.exe")),
        )
        .find(|p| p.is_absolute() && p.is_file())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "未找到 KeePass 2，请先安装官方版或将便携版解压到 %LOCALAPPDATA%\\Programs\\KeePass"
            )
        })?;
    let mut command = std::process::Command::new(&exe);
    command.current_dir(exe.parent().unwrap());
    if let Some(path) = database {
        ensure!(
            path.is_absolute()
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("kdbx"))
                && path.is_file(),
            "请选择本地的 .kdbx 密码库"
        );
        command.arg(path);
    }
    command.spawn()?;
    Ok(())
}

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "NKG Sync";

fn command(config: &Path) -> Result<String> {
    let exe = std::env::current_exe()?;
    let line = format!(
        r#""{}" --background --config "{}""#,
        exe.display(),
        config.display()
    );
    ensure!(
        line.encode_utf16().count() <= 260,
        "启动命令过长，请缩短程序或配置文件路径"
    );
    Ok(line)
}

pub fn autostart(config: &Path) -> Result<bool> {
    let value = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN)
        .and_then(|key| key.get_value::<String, _>(NAME));
    match value {
        Ok(line) => Ok(line == command(config)?),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub fn set_autostart(config: &Path, enabled: bool) -> Result<()> {
    let (run, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN)?;
    if enabled {
        run.set_value(NAME, &command(config)?)?;
    } else if autostart(config)? {
        run.delete_value(NAME)?;
    }
    Ok(())
}
