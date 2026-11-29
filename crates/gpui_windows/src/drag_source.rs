//! Drags of files out of a window, through the shell's own data object.

use anyhow::{Context as _, Result};
use gpui::FileDragPaths;
use gpui_util::ResultExt;
use windows::{
    Win32::{
        Foundation::HWND,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IDataObject},
            Ole::{DROPEFFECT, DROPEFFECT_COPY},
        },
        UI::Shell::{
            BHID_DataObject, CLSID_DragDropHelper, Common::ITEMIDLIST,
            DSH_ALLOWDROPDESCRIPTIONTEXT, IDragSourceHelper2, ILCreateFromPathW, ILFree,
            SHCreateShellItemArrayFromIDLists, SHDoDragDrop,
        },
    },
    core::HSTRING,
};

/// The shell's item ID lists of dragged files, freed on drop.
struct ItemIds(Vec<*const ITEMIDLIST>);

impl ItemIds {
    fn new(paths: &FileDragPaths) -> Result<Self> {
        let mut ids = Self(Vec::with_capacity(paths.entries().len()));
        for (path, _) in paths.entries() {
            let id = unsafe { ILCreateFromPathW(&HSTRING::from(path.as_path())) };
            anyhow::ensure!(!id.is_null(), "The shell has no item {}", path.display());
            ids.0.push(id.cast_const());
        }
        Ok(ids)
    }
}

impl Drop for ItemIds {
    fn drop(&mut self) {
        for id in &self.0 {
            unsafe { ILFree(Some(*id)) };
        }
    }
}

/// Returns the data object Explorer drags for the files at `paths`, with the
/// shell's image of them.
pub(crate) fn file_data_object(paths: &FileDragPaths) -> Result<IDataObject> {
    let ids = ItemIds::new(paths)?;
    let items = unsafe { SHCreateShellItemArrayFromIDLists(&ids.0) }
        .context("Failed to create the dragged shell items")?;
    let data_object: IDataObject = unsafe { items.BindToHandler(None, &BHID_DataObject) }
        .context("Failed to get the shell's data object of the dragged files")?;
    set_drag_image(&data_object)
        .context("Dragging the files without an image")
        .log_err();
    Ok(data_object)
}

fn set_drag_image(data_object: &IDataObject) -> Result<()> {
    let helper: IDragSourceHelper2 =
        unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }?;
    unsafe {
        helper.SetFlags(DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32)?;
        // Without a window, the shell draws the image of the data object's items.
        helper.InitializeFromWindow(None, None, data_object)?;
    }
    Ok(())
}

/// Drags `data_object` from `hwnd` until the user drops or cancels it, and
/// returns what the drop did.
///
/// The shell's modal loop dispatches the window's messages meanwhile, so the
/// caller must not hold GPUI's input callback.
pub(crate) fn drag(hwnd: HWND, data_object: &IDataObject) -> Result<DROPEFFECT> {
    unsafe { SHDoDragDrop(Some(hwnd), data_object, None, DROPEFFECT_COPY) }
        .context("The shell's drag failed")
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        thread,
        time::{Duration, Instant},
    };

    use gpui::FileDragPaths;
    use windows::{
        Win32::{
            Foundation::{POINTL, S_OK},
            System::{
                Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL},
                DataExchange::RegisterClipboardFormatW,
                Ole::{CF_HDROP, DROPEFFECT_COPY, IDropTarget, OleInitialize, ReleaseStgMedium},
                SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
            },
            UI::{
                Shell::{BHID_SFUIObject, HDROP, IShellItem, SHCreateItemFromParsingName},
                WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW},
            },
        },
        core::{HSTRING, w},
    };

    use super::file_data_object;
    use crate::with_file_names;

    const NAME: &str = "Gr\u{fc}\u{df}e aus K\u{f6}ln.txt";
    const ZONE: &str = "[ZoneTransfer]\r\nZoneId=3\r\n";

    fn setup_file(dir: &Path) -> PathBuf {
        unsafe { OleInitialize(None) }.unwrap();
        let file = dir.join(NAME);
        fs::write(&file, "Bring lemonade.").unwrap();
        dunce::canonicalize(file).unwrap()
    }

    fn format(format: u16) -> FORMATETC {
        FORMATETC {
            cfFormat: format,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }

    fn dropped_paths(data_object: &IDataObject) -> Vec<String> {
        let mut paths = Vec::new();
        unsafe {
            let mut medium = data_object.GetData(&format(CF_HDROP.0)).unwrap();
            with_file_names(HDROP(medium.u.hGlobal.0), |path| paths.push(path));
            ReleaseStgMedium(&mut medium);
        }
        paths
    }

    fn zone(file: &Path) -> Option<String> {
        let mut stream = file.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        fs::read_to_string(stream).ok()
    }

    #[test]
    fn data_object_offers_the_exact_paths_as_cf_hdrop() {
        let dir = tempfile::tempdir().unwrap();
        let file = setup_file(dir.path());
        let paths = FileDragPaths::new([(file.clone(), false)]);
        let data_object = file_data_object(&paths).unwrap();
        assert_eq!(dropped_paths(&data_object), [file.display().to_string()]);
    }

    #[test]
    fn data_object_carries_the_shells_drag_image() {
        let dir = tempfile::tempdir().unwrap();
        let file = setup_file(dir.path());
        let data_object = file_data_object(&FileDragPaths::new([(file, false)])).unwrap();
        let image = unsafe { RegisterClipboardFormatW(w!("DragImageBits")) } as u16;
        assert_eq!(unsafe { data_object.QueryGetData(&format(image)) }, S_OK);
    }

    #[test]
    fn missing_file_gives_no_data_object() {
        let dir = tempfile::tempdir().unwrap();
        let file = setup_file(dir.path());
        fs::remove_file(&file).unwrap();
        assert!(file_data_object(&FileDragPaths::new([(file, false)])).is_err());
    }

    #[test]
    fn drop_on_a_folder_copies_the_file_with_its_mark_of_the_web() {
        let source = tempfile::tempdir().unwrap();
        let file = setup_file(source.path());
        let mut stream = file.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        fs::write(stream, ZONE).unwrap();
        let data_object = file_data_object(&FileDragPaths::new([(file, false)])).unwrap();
        let destination = tempfile::tempdir().unwrap();
        unsafe {
            let folder: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(destination.path()), None).unwrap();
            let target: IDropTarget = folder.BindToHandler(None, &BHID_SFUIObject).unwrap();
            let mut effect = DROPEFFECT_COPY;
            target
                .DragEnter(&data_object, MK_LBUTTON, POINTL::default(), &mut effect)
                .unwrap();
            assert_eq!(effect, DROPEFFECT_COPY);
            target
                .Drop(
                    &data_object,
                    MODIFIERKEYS_FLAGS(0),
                    POINTL::default(),
                    &mut effect,
                )
                .unwrap();
        }
        let copy = destination.path().join(NAME);
        let deadline = Instant::now() + Duration::from_secs(20);
        while zone(&copy).is_none() && Instant::now() < deadline {
            // A copy on the shell's own thread calls back into this apartment.
            unsafe {
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fs::read_to_string(&copy).unwrap(), "Bring lemonade.");
        assert_eq!(zone(&copy).as_deref(), Some(ZONE));
    }
}
