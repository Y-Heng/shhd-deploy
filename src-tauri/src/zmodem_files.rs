//! Bounded ZMODEM file I/O. Incomplete downloads never replace the destination.

use std::path::PathBuf;
use tauri::ipc::Response;
use tauri::{Manager, Resource, ResourceId, Webview};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

const CHUNK_SIZE: usize = 64 * 1024;

struct Upload(Mutex<tokio::fs::File>);
impl Resource for Upload {}

struct Download {
    destination: PathBuf,
    file: Mutex<Option<tempfile::NamedTempFile>>,
}
impl Resource for Download {}

#[derive(serde::Serialize)]
pub struct UploadInfo {
    rid: ResourceId,
    size: u64,
}

#[tauri::command]
pub async fn zmodem_open_upload(webview: Webview, path: PathBuf) -> Result<UploadInfo, String> {
    let file = tokio::fs::File::open(path).await.map_err(|error| error.to_string())?;
    let meta = file.metadata().await.map_err(|error| error.to_string())?;
    if !meta.is_file() || meta.len() > u32::MAX as u64 {
        return Err("ZMODEM 仅支持小于 4 GiB 的普通文件；更大的文件请使用 SFTP".into());
    }
    let rid = webview.resources_table().add(Upload(Mutex::new(file)));
    Ok(UploadInfo { rid, size: meta.len() })
}

#[tauri::command]
pub async fn zmodem_read_chunk(webview: Webview, rid: ResourceId, len: usize) -> Result<Response, String> {
    let file = webview.resources_table().get::<Upload>(rid).map_err(|error| error.to_string())?;
    let mut bytes = vec![0; len.min(CHUNK_SIZE)];
    file.0.lock().await.read_exact(&mut bytes).await.map_err(|error| error.to_string())?;
    Ok(Response::new(bytes))
}

#[tauri::command]
pub async fn zmodem_open_download(webview: Webview, path: PathBuf) -> Result<ResourceId, String> {
    let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty()).ok_or("无效的保存路径")?.to_path_buf();
    let file = tokio::task::spawn_blocking(move || tempfile::NamedTempFile::new_in(parent))
        .await.map_err(|error| error.to_string())?.map_err(|error| error.to_string())?;
    Ok(webview.resources_table().add(Download { destination: path, file: Mutex::new(Some(file)) }))
}

#[tauri::command]
pub async fn zmodem_write_chunk(webview: Webview, rid: ResourceId, data: Vec<u8>) -> Result<(), String> {
    use std::io::Write;
    if data.len() > CHUNK_SIZE {
        return Err("ZMODEM 数据块超出限制".into());
    }
    let download = webview.resources_table().get::<Download>(rid).map_err(|error| error.to_string())?;
    tokio::task::spawn_blocking(move || {
        let mut file = download.file.blocking_lock();
        file.as_mut().ok_or("下载文件已关闭")?.write_all(&data).map_err(|error| error.to_string())
    }).await.map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn zmodem_commit_download(webview: Webview, rid: ResourceId) -> Result<(), String> {
    let download = webview.resources_table().take::<Download>(rid).map_err(|error| error.to_string())?;
    tokio::task::spawn_blocking(move || {
        let file = download.file.blocking_lock().take().ok_or("下载文件已关闭")?;
        file.persist(&download.destination).map(|_| ()).map_err(|error| error.to_string())
    }).await.map_err(|error| error.to_string())?
}
