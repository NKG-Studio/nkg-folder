#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod backend;
mod clipboard;
mod disk_usage;
mod drag_drop;
mod files;
mod global_search;
mod instance;
#[cfg(windows)]
mod mft;
mod model;
mod scroll;
mod search;
mod shell_menu;
mod sync;
mod theme;

use clap::Parser;

#[derive(Parser)]
#[command(version, about = "NKG Virtual Folder · 虚拟工作区与云同步")]
struct Options {
    /// 在托盘启动，不请求管理员权限
    #[arg(long)]
    background: bool,
    /// 直接进入云同步面板
    #[arg(long)]
    sync: bool,
    /// 使用独立的同步配置和对应的虚拟工作区
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    /// 只使用当前用户权限
    #[arg(long)]
    standard: bool,
}

fn local_app_data() -> Result<std::path::PathBuf, String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::{
            System::Com::CoTaskMemFree,
            UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
        };
        // Ask Windows for this user's directory; launch-time environment variables
        // must not select a different workspace.
        let directory = unsafe {
            let raw = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None)
                .map_err(|e| format!("无法获取当前用户的本地应用数据目录：{e}"))?;
            let directory = std::ffi::OsString::from_wide(raw.as_wide());
            CoTaskMemFree(Some(raw.0.cast()));
            std::path::PathBuf::from(directory)
        };
        if !directory.is_absolute() {
            return Err("Windows 返回的配置目录不是绝对路径".into());
        }
        Ok(directory)
    }
    #[cfg(not(windows))]
    Err("此程序仅支持 Windows 配置目录".into())
}

fn config_directory() -> Result<std::path::PathBuf, String> {
    local_app_data().map(|dir| dir.join("NkgFolder"))
}

fn main() -> eframe::Result {
    if backend::worker_entry() {
        return Ok(());
    }
    let mut options = Options::parse();
    let mut config_directory = match config_directory() {
        Ok(path) => path,
        Err(error) => {
            rfd::MessageDialog::new()
                .set_title("NKG Virtual Folder — 配置目录错误")
                .set_description(error)
                .set_level(rfd::MessageLevel::Error)
                .show();
            return Ok(());
        }
    };
    // A custom profile must not share panel history or cloud links with the
    // default workspace. Never use a caller-provided directory for the index.
    if let Some(config) = &mut options.config {
        match std::path::absolute(&*config) {
            Ok(path) => *config = path,
            Err(err) => {
                rfd::MessageDialog::new()
                    .set_title("无法解析同步配置路径")
                    .set_description(err.to_string())
                    .set_level(rfd::MessageLevel::Error)
                    .show();
                return Ok(());
            }
        }
        if !nkg_client::default_config_path().is_ok_and(|p| model::same_path(&p, config)) {
            let profile = blake3::hash(config.as_os_str().as_encoded_bytes());
            config_directory = config_directory
                .join("profiles")
                .join(profile.to_hex().as_str());
        }
    }
    let _instance =
        match instance::Instance::acquire(&config_directory, options.background, options.sync) {
            Ok(Some(owner)) => owner,
            Ok(None) => return Ok(()),
            Err(error) => {
                rfd::MessageDialog::new()
                    .set_title("NKG Virtual Folder — 无法打开工作区")
                    .set_description(format!(
                        "{error}\n{}",
                        model::display_path(&config_directory)
                    ))
                    .set_level(rfd::MessageLevel::Error)
                    .show();
                return Ok(());
            }
        };
    if !options.standard && !options.background && !options.sync && options.config.is_none() {
        backend::initialize();
    }
    eframe::run_native(
        "NKG Virtual Folder",
        eframe::NativeOptions {
            viewport: eframe::egui::ViewportBuilder::default()
                .with_icon(
                    eframe::icon_data::from_png_bytes(include_bytes!("../assets/app-icon.png"))
                        .expect("embedded application icon"),
                )
                .with_inner_size([1440.0, 920.0])
                .with_min_inner_size([850.0, 540.0])
                .with_decorations(false)
                .with_drag_and_drop(true),
            ..Default::default()
        },
        Box::new(move |cc| Ok(Box::new(app::FolderApp::new(cc, config_directory, options)))),
    )
}

#[cfg(test)]
fn test_frame(
    ctx: &egui::Context,
    input: egui::RawInput,
    draw: impl FnMut(&mut egui::Ui),
) -> egui::FullOutput {
    let mut output = ctx.run_ui(input, draw);
    // These tests inspect shapes and interactions without a GPU texture consumer.
    output.textures_delta.clear();
    output
}

#[cfg(test)]
fn dropped_file(path: &str) -> egui::DroppedFileHandle {
    #[derive(Debug)]
    struct NativeFile(std::path::PathBuf);
    impl egui::DroppedFile for NativeFile {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            panic!("dispatching a drop must not read file contents")
        }
    }
    std::sync::Arc::new(NativeFile(path.into()))
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn windows_config_directory_is_absolute_and_stable() {
        let directory = super::config_directory().unwrap();
        assert!(directory.is_absolute());
        assert!(directory.ends_with("NkgFolder"));
        assert_eq!(directory, super::config_directory().unwrap());
    }
}
