//! OLE `IDropTarget` の実装。ファイルのドロップ (`CF_HDROP`) だけを受け付ける。

use std::cell::Cell;
use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use windows_sys::Win32::Foundation::{E_NOINTERFACE, E_POINTER, POINT, POINTL, S_OK};
use windows_sys::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
use windows_sys::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_NONE, ReleaseStgMedium,
};
use windows_sys::Win32::UI::Shell::DragQueryFileW;
use windows_sys::core::{GUID, HRESULT, IID_IUnknown, IUnknown_Vtbl};

const IID_IDROP_TARGET: GUID = GUID::from_u128(0x00000122_0000_0000_c000_000000000046);

/// ドラッグ操作の通知先。座標はスクリーン座標で、戻り値はその位置でドロップできるかどうか。
pub trait DropHandler {
    fn drag_enter(&self, paths: Vec<PathBuf>, pt: POINT) -> bool;
    fn drag_over(&self, pt: POINT) -> bool;
    fn drag_leave(&self);
    /// 戻り値は、パスを受け取って処理を予約できたかどうか。
    fn drop_files(&self, paths: Vec<PathBuf>, pt: POINT) -> bool;
}

#[repr(C)]
struct DropTargetVtbl {
    base: IUnknown_Vtbl,
    drag_enter:
        unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINTL, *mut u32) -> HRESULT,
    drag_over: unsafe extern "system" fn(*mut c_void, u32, POINTL, *mut u32) -> HRESULT,
    drag_leave: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    drop: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINTL, *mut u32) -> HRESULT,
}

/// `IDataObject` のうち、`GetData` までの先頭部分。
#[repr(C)]
struct DataObjectVtbl {
    base: IUnknown_Vtbl,
    get_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
}

static VTBL: DropTargetVtbl = DropTargetVtbl {
    base: IUnknown_Vtbl {
        QueryInterface: query_interface,
        AddRef: add_ref,
        Release: release,
    },
    drag_enter,
    drag_over,
    drag_leave,
    drop: drop_files,
};

#[repr(C)]
struct DropTarget {
    vtbl: *const DropTargetVtbl,
    refs: AtomicU32,
    has_files: Cell<bool>,
    /// GetData や ReleaseStgMedium から再入した操作を識別する。登録解除後は None。
    generation: Cell<Option<u64>>,
    handler: Box<dyn DropHandler>,
}

impl DropTarget {
    fn next_operation(&self) -> Option<u64> {
        let next = self.generation.get()?.wrapping_add(1);
        self.generation.set(Some(next));
        Some(next)
    }
}

/// 生成時の参照を 1 つ保持し、破棄時に Release する。
pub struct DropTargetRef(*mut c_void);

impl DropTargetRef {
    pub fn new(handler: Box<dyn DropHandler>) -> Self {
        let target = Box::new(DropTarget {
            vtbl: &VTBL,
            refs: AtomicU32::new(1),
            has_files: Cell::new(false),
            generation: Cell::new(Some(0)),
            handler,
        });
        Self(Box::into_raw(target).cast())
    }

    pub fn as_raw(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for DropTargetRef {
    fn drop(&mut self) {
        // OLE 側に参照が残っても、再利用された HWND の USERDATA を参照させない。
        // SAFETY: new で得た参照を 1 回だけ返す。
        unsafe {
            target(self.0).generation.set(None);
            release(self.0);
        }
    }
}

/// SAFETY: this は参照カウントが残っている DropTarget でなければならない。
unsafe fn target<'a>(this: *mut c_void) -> &'a DropTarget {
    unsafe { &*this.cast::<DropTarget>() }
}

fn same_guid(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

unsafe extern "system" fn query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM の規約により、NULL でない iid と out は有効なポインタ。
    unsafe {
        if same_guid(&*iid, &IID_IUnknown) || same_guid(&*iid, &IID_IDROP_TARGET) {
            add_ref(this);
            *out = this;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: 呼び出し元が参照を保持している。
    unsafe { target(this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: 最後の参照が返されたときだけ Box に戻して解放する。
    unsafe {
        let left = target(this).refs.fetch_sub(1, Ordering::Release) - 1;
        if left == 0 {
            fence(Ordering::Acquire);
            std::mem::drop(Box::from_raw(this.cast::<DropTarget>()));
        }
        left
    }
}

unsafe extern "system" fn drag_enter(
    this: *mut c_void,
    data: *mut c_void,
    _keys: u32,
    pt: POINTL,
    effect: *mut u32,
) -> HRESULT {
    // SAFETY: OLE が有効な IDataObject と effect を渡す。
    unsafe {
        let target = target(this);
        let Some(generation) = target.next_operation() else {
            set_effect(effect, false);
            return S_OK;
        };
        if target.has_files.replace(false) {
            target.handler.drag_leave();
        }
        let paths = with_hdrop(data, file_paths).unwrap_or_default();
        if target.generation.get() != Some(generation) {
            set_effect(effect, false);
            return S_OK;
        }
        target.has_files.set(!paths.is_empty());
        let accepted = !paths.is_empty() && target.handler.drag_enter(paths, point(pt));
        set_effect(
            effect,
            accepted && target.generation.get() == Some(generation),
        );
    }
    S_OK
}

unsafe extern "system" fn drag_over(
    this: *mut c_void,
    _keys: u32,
    pt: POINTL,
    effect: *mut u32,
) -> HRESULT {
    // SAFETY: drag_enter と同じ。
    unsafe {
        let target = target(this);
        let generation = target.generation.get();
        let accepted = generation.is_some()
            && target.has_files.get()
            && target.handler.drag_over(point(pt))
            && target.generation.get() == generation;
        set_effect(effect, accepted);
    }
    S_OK
}

unsafe extern "system" fn drag_leave(this: *mut c_void) -> HRESULT {
    // SAFETY: drag_enter と同じ。
    unsafe {
        let target = target(this);
        if target.next_operation().is_some() {
            target.has_files.set(false);
            target.handler.drag_leave();
        }
    }
    S_OK
}

unsafe extern "system" fn drop_files(
    this: *mut c_void,
    data: *mut c_void,
    _keys: u32,
    pt: POINTL,
    effect: *mut u32,
) -> HRESULT {
    // SAFETY: drag_enter と同じ。
    unsafe {
        let target = target(this);
        let Some(generation) = target.next_operation() else {
            set_effect(effect, false);
            return S_OK;
        };
        let copyable = !effect.is_null() && *effect & DROPEFFECT_COPY != 0;
        let paths = if copyable {
            with_hdrop(data, file_paths).unwrap_or_default()
        } else {
            Vec::new()
        };
        if target.generation.get() != Some(generation) {
            set_effect(effect, false);
            return S_OK;
        }
        target.has_files.set(false);
        let accepted = if paths.is_empty() {
            target.handler.drag_leave();
            false
        } else {
            target.handler.drop_files(paths, point(pt))
        };
        set_effect(effect, accepted);
    }
    S_OK
}

fn point(pt: POINTL) -> POINT {
    POINT { x: pt.x, y: pt.y }
}

/// ドラッグ元が元ファイルを消さないよう、受け入れる場合も MOVE は返さずコピーとして扱う。
unsafe fn set_effect(effect: *mut u32, accepted: bool) {
    // SAFETY: NULL でなければ、OLE が渡した有効なポインタ。
    unsafe {
        if !effect.is_null() {
            *effect = if accepted {
                *effect & DROPEFFECT_COPY
            } else {
                DROPEFFECT_NONE
            };
        }
    }
}

unsafe fn with_hdrop<T>(data: *mut c_void, f: impl FnOnce(*mut c_void) -> T) -> Option<T> {
    if data.is_null() {
        return None;
    }
    let format = FORMATETC {
        cfFormat: CF_HDROP,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    };
    // SAFETY: data は IDataObject で、GetData が成功したときの medium は ReleaseStgMedium で解放する。
    unsafe {
        let mut medium: STGMEDIUM = std::mem::zeroed();
        let vtbl = *data.cast::<*const DataObjectVtbl>();
        if ((*vtbl).get_data)(data, &format, &mut medium) < 0 {
            return None;
        }
        let result = (medium.tymed == TYMED_HGLOBAL as u32 && !medium.u.hGlobal.is_null())
            .then(|| f(medium.u.hGlobal));
        ReleaseStgMedium(&mut medium);
        result
    }
}

fn file_count(hdrop: *mut c_void) -> usize {
    // SAFETY: 件数の問い合わせではバッファを使わない。
    unsafe { DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0) as usize }
}

fn file_paths(hdrop: *mut c_void) -> Vec<PathBuf> {
    (0..file_count(hdrop) as u32)
        .filter_map(|index| {
            // SAFETY: 必要な長さを問い合わせ、終端の NUL を含む大きさのバッファを渡す。
            unsafe {
                let len = DragQueryFileW(hdrop, index, std::ptr::null_mut(), 0);
                let mut buffer = vec![0u16; len as usize + 1];
                let copied = DragQueryFileW(hdrop, index, buffer.as_mut_ptr(), len + 1);
                (copied > 0).then(|| PathBuf::from(OsString::from_wide(&buffer[..copied as usize])))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use windows_sys::Win32::Foundation::{E_OUTOFMEMORY, GlobalFree};
    use windows_sys::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows_sys::Win32::UI::Shell::DROPFILES;

    #[derive(Default)]
    struct Log {
        events: RefCell<Vec<String>>,
        paths: RefCell<Vec<PathBuf>>,
        refuse_drop: Cell<bool>,
    }

    const IID_IDATA_OBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);

    struct Recorder(Rc<Log>);

    impl DropHandler for Recorder {
        fn drag_enter(&self, paths: Vec<PathBuf>, pt: POINT) -> bool {
            let names: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
            self.0
                .events
                .borrow_mut()
                .push(format!("enter {} {},{}", names.join("|"), pt.x, pt.y));
            true
        }
        fn drag_over(&self, pt: POINT) -> bool {
            pt.x >= 0
        }
        fn drag_leave(&self) {
            self.0.events.borrow_mut().push("leave".into());
        }
        fn drop_files(&self, paths: Vec<PathBuf>, _pt: POINT) -> bool {
            *self.0.paths.borrow_mut() = paths;
            !self.0.refuse_drop.get()
        }
    }

    #[repr(C)]
    struct FakeDataObject {
        vtbl: *const DataObjectVtbl,
        refs: AtomicU32,
        paths: Vec<&'static str>,
        leave_during_get_data: *mut c_void,
    }

    unsafe extern "system" fn fake_query_interface(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() || iid.is_null() {
            return E_POINTER;
        }
        unsafe {
            if same_guid(&*iid, &IID_IUnknown) || same_guid(&*iid, &IID_IDATA_OBJECT) {
                fake_add_ref(this);
                *out = this;
                S_OK
            } else {
                *out = std::ptr::null_mut();
                E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn fake_add_ref(this: *mut c_void) -> u32 {
        unsafe {
            let refs = &(*this.cast::<FakeDataObject>()).refs;
            refs.fetch_add(1, Ordering::Relaxed) + 1
        }
    }

    /// 実体はテスト関数のローカル変数なので、参照がなくなっても解放しない。
    unsafe extern "system" fn fake_release(this: *mut c_void) -> u32 {
        unsafe {
            let refs = &(*this.cast::<FakeDataObject>()).refs;
            refs.fetch_sub(1, Ordering::Relaxed) - 1
        }
    }

    unsafe extern "system" fn fake_get_data(
        this: *mut c_void,
        format: *const FORMATETC,
        medium: *mut STGMEDIUM,
    ) -> HRESULT {
        unsafe {
            let data = &*this.cast::<FakeDataObject>();
            if !data.leave_during_get_data.is_null() {
                drag_leave(data.leave_during_get_data);
            }
            let paths = &data.paths;
            if (*format).cfFormat != CF_HDROP || paths.is_empty() {
                return E_NOINTERFACE;
            }
            let mut names: Vec<u16> = Vec::new();
            for path in paths {
                names.extend(path.encode_utf16().chain(Some(0)));
            }
            names.push(0);
            let header = size_of::<DROPFILES>();
            let global = GlobalAlloc(GHND, header + names.len() * 2);
            if global.is_null() {
                return E_OUTOFMEMORY;
            }
            let base = GlobalLock(global).cast::<u8>();
            if base.is_null() {
                GlobalFree(global);
                return E_OUTOFMEMORY;
            }
            base.cast::<DROPFILES>().write_unaligned(DROPFILES {
                pFiles: header as u32,
                pt: POINT { x: 0, y: 0 },
                fNC: 0,
                fWide: 1,
            });
            std::ptr::copy_nonoverlapping(
                names.as_ptr().cast::<u8>(),
                base.add(header),
                names.len() * 2,
            );
            GlobalUnlock(global);
            (*medium).tymed = TYMED_HGLOBAL as u32;
            (*medium).u.hGlobal = global;
            (*medium).pUnkForRelease = std::ptr::null_mut();
            S_OK
        }
    }

    static FAKE_VTBL: DataObjectVtbl = DataObjectVtbl {
        base: IUnknown_Vtbl {
            QueryInterface: fake_query_interface,
            AddRef: fake_add_ref,
            Release: fake_release,
        },
        get_data: fake_get_data,
    };

    fn fake(paths: Vec<&'static str>) -> FakeDataObject {
        FakeDataObject {
            vtbl: &FAKE_VTBL,
            refs: AtomicU32::new(1),
            paths,
            leave_during_get_data: std::ptr::null_mut(),
        }
    }

    #[test]
    fn query_interface_and_reference_count() {
        let log = Rc::new(Log::default());
        let target = DropTargetRef::new(Box::new(Recorder(Rc::clone(&log))));
        let this = target.as_raw();
        let mut out = std::ptr::null_mut();
        unsafe {
            for iid in [IID_IUnknown, IID_IDROP_TARGET] {
                assert_eq!(query_interface(this, &iid, &mut out), S_OK);
                assert_eq!(out, this);
                assert_eq!(release(this), 1);
            }
            let other = GUID::from_u128(1);
            assert_eq!(query_interface(this, &other, &mut out), E_NOINTERFACE);
            assert!(out.is_null());
        }
        assert_eq!(Rc::strong_count(&log), 2);
        std::mem::drop(target);
        assert_eq!(Rc::strong_count(&log), 1, "最後の Release で解放される");
    }

    #[test]
    fn drag_and_drop_delivers_paths() {
        let log = Rc::new(Log::default());
        let target = DropTargetRef::new(Box::new(Recorder(Rc::clone(&log))));
        let this = target.as_raw();
        let mut data = fake(vec![r"C:\写真\a b.png", r"D:\folder"]);
        let data = (&raw mut data).cast::<c_void>();
        let all_effects = 7;
        unsafe {
            let vtbl = &**this.cast::<*const DropTargetVtbl>();
            let mut effect = all_effects;
            (vtbl.drag_enter)(this, data, 0, POINTL { x: -30, y: 40 }, &mut effect);
            assert_eq!(effect, DROPEFFECT_COPY);

            effect = all_effects;
            (vtbl.drag_over)(this, 0, POINTL { x: -1, y: 0 }, &mut effect);
            assert_eq!(effect, DROPEFFECT_NONE);

            effect = all_effects;
            (vtbl.drop)(this, data, 0, POINTL { x: 1, y: 1 }, &mut effect);
            assert_eq!(effect, DROPEFFECT_COPY);
        }
        assert_eq!(
            *log.events.borrow(),
            [r"enter C:\写真\a b.png|D:\folder -30,40"]
        );
        assert_eq!(
            *log.paths.borrow(),
            [
                PathBuf::from(r"C:\写真\a b.png"),
                PathBuf::from(r"D:\folder")
            ]
        );
    }

    #[test]
    fn drop_is_refused_without_copy_effect_or_when_not_queued() {
        const DROPEFFECT_MOVE: u32 = 2;
        let log = Rc::new(Log::default());
        let target = DropTargetRef::new(Box::new(Recorder(Rc::clone(&log))));
        let this = target.as_raw();
        let mut data = fake(vec![r"C:\a.png"]);
        let raw = (&raw mut data).cast::<c_void>();
        let pt = POINTL { x: 1, y: 1 };
        unsafe {
            let mut effect = DROPEFFECT_MOVE;
            drop_files(this, raw, 0, pt, &mut effect);
            assert_eq!(effect, DROPEFFECT_NONE);
            drop_files(this, raw, 0, pt, std::ptr::null_mut());
            assert!(log.paths.borrow().is_empty(), "ハンドラを呼び出さない");
            assert_eq!(*log.events.borrow(), ["leave", "leave"]);

            log.refuse_drop.set(true);
            effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
            drop_files(this, raw, 0, pt, &mut effect);
            assert_eq!(effect, DROPEFFECT_NONE);
            assert_eq!(log.paths.borrow().len(), 1);
        }
        assert_eq!(data.refs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn reentrant_leave_invalidates_enter_and_drop() {
        let log = Rc::new(Log::default());
        let target = DropTargetRef::new(Box::new(Recorder(Rc::clone(&log))));
        let this = target.as_raw();
        let mut data = fake(vec![r"C:\a.png"]);
        data.leave_during_get_data = this;
        let raw = (&raw mut data).cast::<c_void>();
        unsafe {
            for operation in [drag_enter, drop_files] {
                let mut effect = DROPEFFECT_COPY;
                operation(this, raw, 0, POINTL::default(), &mut effect);
                assert_eq!(effect, DROPEFFECT_NONE);
            }
            assert_eq!(*log.events.borrow(), ["leave", "leave"]);
            assert!(log.paths.borrow().is_empty());
            add_ref(this);
            drop(target);
            drag_leave(this);
            assert_eq!(log.events.borrow().len(), 2);
            release(this);
        }
    }

    #[test]
    fn data_without_files_is_refused() {
        let log = Rc::new(Log::default());
        let target = DropTargetRef::new(Box::new(Recorder(Rc::clone(&log))));
        let this = target.as_raw();
        let mut data = fake(Vec::new());
        let data = (&raw mut data).cast::<c_void>();
        unsafe {
            let mut effect = 7;
            drag_enter(this, data, 0, POINTL { x: 1, y: 1 }, &mut effect);
            assert_eq!(effect, DROPEFFECT_NONE);
            effect = 7;
            drag_over(this, 0, POINTL { x: 1, y: 1 }, &mut effect);
            assert_eq!(effect, DROPEFFECT_NONE);
        }
        assert!(log.events.borrow().is_empty());
    }
}
