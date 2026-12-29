//! Windows 桌面快捷方式图标，偏好由快捷方式本身保存。

/// 当前程序对同名桌面快捷方式图标的读取结果。
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DesktopIconStatus {
    /// 尚无快捷方式，或已有快捷方式使用程序默认图标。
    Default,
    /// 当前程序的快捷方式使用另一份图标文件。
    Custom,
    /// 同名快捷方式未指向当前运行的程序文件。
    Conflict,
}

/// 读取当前应用的桌面图标状态。快捷方式属于其他程序文件时返回冲突状态。
#[tauri::command]
pub async fn has_custom_desktop_icon(app: tauri::AppHandle) -> Result<DesktopIconStatus, String> {
    #[cfg(windows)]
    return windows_shortcut::status(app.package_info().name.clone()).await;
    #[cfg(not(windows))]
    {
        let _ = app;
        Ok(DesktopIconStatus::Default)
    }
}

#[tauri::command]
pub async fn set_desktop_icon(app: tauri::AppHandle, path: Option<String>) -> Result<(), String> {
    #[cfg(windows)]
    return windows_shortcut::update(app.package_info().name.clone(), path).await;
    #[cfg(not(windows))]
    {
        let _ = (app, path);
        Err("桌面快捷方式图标设置仅支持 Windows".into())
    }
}

#[cfg(windows)]
mod windows_shortcut {
    use super::DesktopIconStatus;
    use anyhow::{bail, Context, Result};
    use std::ffi::OsString;
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED, STGM_READ,
    };
    use windows::Win32::UI::Shell::{
        IShellLinkW, SHChangeNotify, ShellLink, SHCNE_CREATE, SHCNE_UPDATEITEM, SHCNF_PATHW,
        SLGP_RAWPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, LoadImageW, HICON, IMAGE_ICON, LR_LOADFROMFILE,
    };

    const MAX_ICON_BYTES: u64 = 8 * 1024 * 1024;
    static SHORTCUT_LOCK: Mutex<()> = Mutex::new(());

    struct ComApartment;

    impl ComApartment {
        fn init() -> Result<Self> {
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
            Ok(Self)
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> PathBuf {
        let end = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..end]).into()
    }

    fn shortcut_path(app_name: &str) -> Result<PathBuf> {
        let desktop = dirs::desktop_dir().context("找不到当前用户的桌面目录")?;
        Ok(desktop.join(format!("{app_name}.lnk")))
    }

    /// 打开指定的快捷方式。文件尚不存在时，返回可用于创建的空快捷方式对象。
    fn open_link(path: &Path) -> Result<(IShellLinkW, IPersistFile, bool)> {
        let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)? };
        let file: IPersistFile = link.cast()?;
        let exists = path.try_exists()?;
        if exists {
            unsafe { file.Load(PCWSTR(wide(path).as_ptr()), STGM_READ)? };
        }
        Ok((link, file, exists))
    }

    /// 读取快捷方式目标，并核对它是否指向当前运行的可执行文件 `exe`。
    fn targets_current_exe(link: &IShellLinkW, exe: &Path) -> Result<bool> {
        let mut target = [0; 1024];
        unsafe { link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)? };
        let target = from_wide(&target);
        Ok(target == exe || target.canonicalize().ok() == Some(exe.canonicalize()?))
    }

    fn icon_location(link: &IShellLinkW) -> Result<PathBuf> {
        let mut buf = [0; 1024];
        let mut index = 0;
        unsafe { link.GetIconLocation(&mut buf, &mut index)? };
        Ok(from_wide(&buf))
    }

    fn copy_icon(source: &Path, dir: &Path) -> Result<tempfile::TempPath> {
        if !source.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("ico")) {
            bail!("请选择 .ico 图标文件");
        }
        let file = File::open(source).context("无法读取所选图标")?;
        let mut bytes = Vec::new();
        file.take(MAX_ICON_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ICON_BYTES {
            bail!("图标文件不能超过 8 MB");
        }
        if !bytes.starts_with(&[0, 0, 1, 0]) {
            bail!("所选文件不是有效的 ICO 图标");
        }
        fs::create_dir_all(dir)?;
        let mut icon = tempfile::Builder::new().prefix("icon-").suffix(".ico").tempfile_in(dir)?;
        icon.write_all(&bytes)?;
        let icon = icon.into_temp_path();
        unsafe {
            let handle = LoadImageW(None, PCWSTR(wide(&icon).as_ptr()), IMAGE_ICON, 0, 0, LR_LOADFROMFILE)
                .context("Windows 无法读取所选 ICO 图标")?;
            DestroyIcon(HICON(handle.0))?;
        }
        Ok(icon)
    }

    /// 只读检查桌面快捷方式。只有确认目标为 `exe` 后才读取图标位置。
    fn read_icon_status(path: &Path, exe: &Path) -> Result<DesktopIconStatus> {
        let _apartment = ComApartment::init()?;
        let (link, _, exists) = open_link(path)?;
        if !exists {
            return Ok(DesktopIconStatus::Default);
        }
        if !targets_current_exe(&link, exe)? {
            return Ok(DesktopIconStatus::Conflict);
        }
        let current = icon_location(&link)?;
        if current.as_os_str().is_empty() || current == exe {
            Ok(DesktopIconStatus::Default)
        } else {
            Ok(DesktopIconStatus::Custom)
        }
    }

    /// 设置或重置桌面快捷方式图标。处理图标文件前先确认快捷方式目标是 `exe`。
    fn update_icon(path: &Path, exe: &Path, dir: &Path, source: Option<&Path>) -> Result<()> {
        let _apartment = ComApartment::init()?;
        let (link, file, exists) = open_link(path)?;
        if exists && !targets_current_exe(&link, exe)? {
            bail!("桌面同名快捷方式指向其他程序或另一份 KurumiDeploy，请先检查该快捷方式");
        }
        let previous = if exists { icon_location(&link)? } else { PathBuf::new() };
        let mut custom = source.map(|source| copy_icon(source, dir)).transpose()?;
        let icon = custom.as_deref().unwrap_or(exe);
        let path_wide = wide(path);
        unsafe {
            if !exists {
                link.SetPath(PCWSTR(wide(exe).as_ptr()))?;
            }
            link.SetIconLocation(PCWSTR(wide(icon).as_ptr()), 0)?;
            file.Save(PCWSTR(path_wide.as_ptr()), true)?;
            SHChangeNotify(
                if exists { SHCNE_UPDATEITEM } else { SHCNE_CREATE },
                SHCNF_PATHW,
                Some(path_wide.as_ptr().cast()),
                None,
            );
        }
        if let Some(icon) = &mut custom {
            icon.disable_cleanup(true);
        }
        if previous.parent() == Some(dir)
            && previous.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("ico"))
        {
            let _ = fs::remove_file(previous);
        }
        Ok(())
    }

    /// 在后台读取 `app_name` 对应的桌面快捷方式图标状态。
    pub(super) async fn status(app_name: String) -> Result<DesktopIconStatus, String> {
        run(move || read_icon_status(&shortcut_path(&app_name)?, &std::env::current_exe()?)).await
    }

    pub(super) async fn update(app_name: String, source: Option<String>) -> Result<(), String> {
        run(move || {
            update_icon(
                &shortcut_path(&app_name)?,
                &std::env::current_exe()?,
                &crate::config::config_dir().join("desktop-icons"),
                source.as_deref().map(Path::new),
            )
        })
        .await
    }

    async fn run<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T, String> {
        tauri::async_runtime::spawn_blocking(move || {
            let _guard = SHORTCUT_LOCK.lock().map_err(|_| anyhow::anyhow!("无法访问桌面快捷方式"))?;
            work()
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// 使用临时目录模拟开发版与安装版共存，验证同名快捷方式可读且写入受保护。
        #[test]
        fn foreign_shortcut_reports_conflict_and_blocks_changes() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let shortcut = temp.path().join("KurumiDeploy.lnk");
            let icon_dir = temp.path().join("icons");
            let selected = temp.path().join("图标测试.ico");
            let exe = std::env::current_exe()?;
            let other_exe = temp.path().join(exe.file_name().context("缺少程序文件名")?);
            fs::write(&other_exe, b"another executable")?;
            fs::write(&selected, include_bytes!("../icons/icon.ico"))?;
            update_icon(&shortcut, &other_exe, &icon_dir, None)?;
            let original = fs::read(&shortcut)?;

            assert_eq!(read_icon_status(&shortcut, &exe)?, DesktopIconStatus::Conflict);
            assert!(update_icon(&shortcut, &exe, &icon_dir, Some(&selected)).is_err());
            assert!(update_icon(&shortcut, &exe, &icon_dir, None).is_err());
            assert_eq!(fs::read(&shortcut)?, original);
            assert!(!icon_dir.exists());
            Ok(())
        }

        #[test]
        fn shortcut_icon_survives_source_removal_and_resets() -> Result<()> {
            let temp = tempfile::tempdir()?;
            let shortcut = temp.path().join("KurumiDeploy.lnk");
            let icon_dir = temp.path().join("icons");
            let selected = temp.path().join("图标测试.ico");
            let exe = std::env::current_exe()?;
            fs::write(&selected, include_bytes!("../icons/icon.ico"))?;
            assert_eq!(read_icon_status(&shortcut, &exe)?, DesktopIconStatus::Default);
            update_icon(&shortcut, &exe, &icon_dir, Some(&selected))?;
            fs::remove_file(&selected)?;
            assert_eq!(read_icon_status(&shortcut, &exe)?, DesktopIconStatus::Custom);
            let _apartment = ComApartment::init()?;
            let (link, _, _) = open_link(&shortcut)?;
            let copied = icon_location(&link)?;
            assert_eq!(copied.parent(), Some(icon_dir.as_path()));
            assert!(copied.is_file());
            drop(link);

            fs::write(&selected, b"invalid icon")?;
            assert!(update_icon(&shortcut, &exe, &icon_dir, Some(&selected)).is_err());
            assert_eq!(read_icon_status(&shortcut, &exe)?, DesktopIconStatus::Custom);
            update_icon(&shortcut, &exe, &icon_dir, None)?;
            assert_eq!(read_icon_status(&shortcut, &exe)?, DesktopIconStatus::Default);
            assert!(!copied.exists());
            Ok(())
        }
    }
}
