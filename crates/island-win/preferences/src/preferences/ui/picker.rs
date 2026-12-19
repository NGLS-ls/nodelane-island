use crate::native::Apartment;
use island_core::stage::WindowMode;
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::{
            Input::KeyboardAndMouse::GetActiveWindow,
            Shell::{
                Common::COMDLG_FILTERSPEC, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
                FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
                SIGDN_FILESYSPATH,
            },
        },
    },
    core::{HRESULT, Result, w},
};

#[derive(Clone, Copy)]
pub enum Pick {
    Package,
    Application(WindowMode),
    LocalFile,
    LocalDir,
}

pub async fn pick_file(kind: Pick) -> std::result::Result<Option<PathBuf>, String> {
    // GPUI 的通用路径选择器没有扩展名过滤；独立 STA 只返回路径。
    // SAFETY: 仅取当前 UI 线程的活动窗口作为系统对话框所有者。
    let owner = unsafe { GetActiveWindow() }.0 as isize;
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new()
        .name("Island file picker".into())
        .spawn(move || {
            let result =
                choose(HWND(owner as _), kind).map_err(|err| format!("无法选择文件：{err}"));
            let _ = tx.try_send(result);
        })
        .map_err(|err| err.to_string())?;
    rx.recv().await.map_err(|_| "文件选择器已退出".to_owned())?
}

fn choose(owner: HWND, kind: Pick) -> Result<Option<PathBuf>> {
    let _sta = Apartment::init()?;
    // SAFETY: COM 对象和过滤器在同一 STA 使用；目录选择不设置文件类型过滤；复制系统返回的路径后释放任务内存。
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let options = dialog.GetOptions()? | FOS_FORCEFILESYSTEM;
        match kind {
            Pick::LocalDir => {
                dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_PATHMUSTEXIST)?;
            }
            Pick::Package | Pick::Application(_) | Pick::LocalFile => {
                dialog.SetOptions(options | FOS_FILEMUSTEXIST)?;
                let (name, spec) = match kind {
                    Pick::Package => (w!("NodeLane Island 插件包 (*.island)"), w!("*.island")),
                    Pick::Application(_) => (w!("应用程序 (*.exe)"), w!("*.exe")),
                    Pick::LocalFile => (w!("NodeLane Island 本地插件 (*.lua)"), w!("*.lua")),
                    Pick::LocalDir => unreachable!(),
                };
                dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
                    pszName: name,
                    pszSpec: spec,
                }])?;
            }
        }
        if let Err(err) = dialog.Show(Some(owner)) {
            return if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                Ok(None)
            } else {
                Err(err)
            };
        }
        let raw = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = OsString::from_wide(raw.as_wide());
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(Some(path.into()))
    }
}
