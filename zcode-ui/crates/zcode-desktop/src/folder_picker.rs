use tao::{platform::windows::WindowExtWindows, window::Window};
use windows::Win32::{
    Foundation::{ERROR_CANCELLED, HWND},
    System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
    UI::Shell::{
        FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST,
        FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
    },
};

// WebView2 has initialized the GUI thread's STA. Keep the dialog modal to ZCode.
pub fn pick(owner: &Window, multiple: bool) -> windows::core::Result<Vec<String>> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mut flags = dialog.GetOptions()?
            | FOS_PICKFOLDERS
            | FOS_FORCEFILESYSTEM
            | FOS_PATHMUSTEXIST
            | FOS_NOCHANGEDIR;
        if multiple {
            flags |= FOS_ALLOWMULTISELECT;
        }
        dialog.SetOptions(flags)?;
        if let Err(err) = dialog.Show(Some(HWND(owner.hwnd() as _))) {
            if err.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(Vec::new());
            }
            return Err(err);
        }
        let items = dialog.GetResults()?;
        let mut paths = Vec::new();
        for index in 0..items.GetCount()? {
            let item = items.GetItemAt(index)?;
            let ptr = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = ptr.to_string();
            CoTaskMemFree(Some(ptr.0.cast()));
            paths.push(path?);
        }
        Ok(paths)
    }
}
