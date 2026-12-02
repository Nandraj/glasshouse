#![allow(unsafe_op_in_unsafe_fn)]
//! Clipboard redirection (CLIPRDR): text, images (DIB) and files, both directions.
//!
//! * Host -> client: text/DIB are read lazily when the client pastes; files are served
//!   from the paths in the host clipboard (CF_HDROP) via FileContents requests.
//! * Client -> host: text/DIB are written to the host clipboard. Files are downloaded
//!   (size/count limited, names sanitised) into the download folder and then placed on the
//!   clipboard as CF_HDROP so a normal Ctrl+V in Explorer copies them.
//!
//! All Win32 clipboard work happens on one dedicated window thread per connection.

use crate::state::{UiEvent, UiSink};
use crate::transfer::{self, Entry, Limits};
use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory, ClipboardMessage};
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_core::impl_as_any;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const CF_UNICODETEXT: u32 = 13;
const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;
const CHUNK: u32 = 1024 * 1024;
const MAX_TEXT_BYTES: usize = 64 * 1024 * 1024;
const WM_CMD: u32 = WM_APP + 10;

#[derive(Clone)]
pub struct ClipOptions {
    pub files: bool,
    pub download_dir: PathBuf,
    pub limits: Limits,
}

pub struct ClipboardFactory {
    sender: Option<UnboundedSender<ServerEvent>>,
    opts: ClipOptions,
    ui: Arc<dyn UiSink>,
}

impl ClipboardFactory {
    pub fn new(opts: ClipOptions, ui: Arc<dyn UiSink>) -> Self {
        Self { sender: None, opts, ui }
    }
}

impl ServerEventSender for ClipboardFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.sender = Some(sender);
    }
}

impl CliprdrServerFactory for ClipboardFactory {}

impl CliprdrBackendFactory for ClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let q = Arc::new(Queue { cmds: Mutex::new(VecDeque::new()), hwnd: AtomicIsize::new(0) });
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let (q2, sender, opts, ui) = (q.clone(), self.sender.clone(), self.opts.clone(), self.ui.clone());
        let thread = std::thread::Builder::new()
            .name("glasshouse-clipboard".into())
            .spawn(move || window_thread(q2, sender, opts, ui, ready_tx))
            .ok();
        if !ready_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap_or(false) {
            warn!("clipboard window failed to start; clipboard redirection disabled for this session");
        }
        Box::new(WinClipboard { q, thread, temp_dir: self.opts.download_dir.to_string_lossy().into_owned() })
    }
}

#[derive(Debug)]
struct Queue {
    cmds: Mutex<VecDeque<Cmd>>,
    hwnd: AtomicIsize,
}

impl Queue {
    fn push(&self, c: Cmd) {
        self.cmds.lock().unwrap().push_back(c);
        let h = self.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[derive(Debug)]
enum Cmd {
    Ready,
    RemoteCopy(Vec<ClipboardFormat>),
    FormatDataRequest(ClipboardFormatId),
    FormatDataResponse { error: bool, data: Vec<u8> },
    FileContentsRequest(FileContentsRequest),
    FileContentsResponse { stream_id: u32, error: bool, data: Vec<u8> },
    RemoteFileList(Vec<FileDescriptor>, Option<u32>),
    Quit,
}

#[derive(Debug)]
pub struct WinClipboard {
    q: Arc<Queue>,
    thread: Option<std::thread::JoinHandle<()>>,
    temp_dir: String,
}

impl_as_any!(WinClipboard);

impl Drop for WinClipboard {
    fn drop(&mut self) {
        self.q.push(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl CliprdrBackend for WinClipboard {
    fn temporary_directory(&self) -> &str {
        &self.temp_dir
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }
    fn on_ready(&mut self) {
        self.q.push(Cmd::Ready);
    }
    fn on_request_format_list(&mut self) {
        self.q.push(Cmd::Ready);
    }
    fn on_process_negotiated_capabilities(&mut self, _c: ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        self.q.push(Cmd::RemoteCopy(formats.to_vec()));
    }
    fn on_format_data_request(&mut self, r: FormatDataRequest) {
        self.q.push(Cmd::FormatDataRequest(r.format));
    }
    fn on_format_data_response(&mut self, r: FormatDataResponse<'_>) {
        self.q.push(Cmd::FormatDataResponse { error: r.is_error(), data: r.data().to_vec() });
    }
    fn on_file_contents_request(&mut self, r: FileContentsRequest) {
        self.q.push(Cmd::FileContentsRequest(r));
    }
    fn on_file_contents_response(&mut self, r: FileContentsResponse<'_>) {
        self.q.push(Cmd::FileContentsResponse { stream_id: r.stream_id(), error: r.is_error(), data: r.data().to_vec() });
    }
    fn on_lock(&mut self, _id: LockDataId) {}
    fn on_unlock(&mut self, _id: LockDataId) {}
    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        self.q.push(Cmd::RemoteFileList(files.to_vec(), clip_data_id));
    }
}

// ---------------------------------------------------------------------------
// Window thread
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Req {
    Text,
    Dib,
}

struct Download {
    plan: transfer::Plan,
    clip_data_id: Option<u32>,
    /// Index into `plan.entries` currently being fetched.
    cur: usize,
    pos: u64,
    out: Option<File>,
    stream_id: u32,
    outstanding: Option<(u32, u32)>, // (stream_id, requested bytes)
    root: PathBuf,
}

struct Worker {
    q: Arc<Queue>,
    sender: Option<UnboundedSender<ServerEvent>>,
    opts: ClipOptions,
    ui: Arc<dyn UiSink>,
    requested: Option<Req>,
    local_files: Vec<Option<PathBuf>>,
    ignore_seq: u32,
    dl: Option<Download>,
    next_stream: u32,
}

thread_local! {
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
}

fn window_thread(
    q: Arc<Queue>,
    sender: Option<UnboundedSender<ServerEvent>>,
    opts: ClipOptions,
    ui: Arc<dyn UiSink>,
    ready: std::sync::mpsc::SyncSender<bool>,
) {
    unsafe {
        let inst = match GetModuleHandleW(None) {
            Ok(i) => i,
            Err(_) => {
                let _ = ready.send(false);
                return;
            }
        };
        let class = w!("glasshouse_clipboard_window");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc); // fails harmlessly if already registered
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("glasshouse clipboard"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(inst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                let _ = ready.send(false);
                return;
            }
        };
        if AddClipboardFormatListener(hwnd).is_err() {
            warn!("AddClipboardFormatListener failed");
        }
        WORKER.with(|w| {
            *w.borrow_mut() = Some(Worker {
                q: q.clone(),
                sender,
                opts,
                ui,
                requested: None,
                local_files: Vec::new(),
                ignore_seq: 0,
                dl: None,
                next_stream: 1,
            })
        });
        q.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
        let _ = ready.send(true);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = RemoveClipboardFormatListener(hwnd);
        let _ = DestroyWindow(hwnd);
        q.hwnd.store(0, Ordering::SeqCst);
        WORKER.with(|w| *w.borrow_mut() = None);
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            WORKER.with(|w| {
                if let Some(w) = w.borrow_mut().as_mut() {
                    w.host_changed();
                }
            });
            LRESULT(0)
        }
        WM_CMD => {
            loop {
                let cmd = WORKER.with(|w| w.borrow().as_ref().and_then(|w| w.q.cmds.lock().unwrap().pop_front()));
                let Some(cmd) = cmd else { break };
                if matches!(cmd, Cmd::Quit) {
                    PostQuitMessage(0);
                    break;
                }
                WORKER.with(|w| {
                    if let Some(w) = w.borrow_mut().as_mut() {
                        w.handle(cmd);
                    }
                });
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

// --- Win32 clipboard helpers ------------------------------------------------

unsafe fn open_clipboard(hwnd: Option<HWND>) -> bool {
    for _ in 0..20 {
        if OpenClipboard(hwnd).is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

fn read_format(fmt: u32) -> Option<Vec<u8>> {
    unsafe {
        if !open_clipboard(None) {
            return None;
        }
        let r = (|| {
            let h = GetClipboardData(fmt).ok()?;
            let g = HGLOBAL(h.0);
            let size = GlobalSize(g);
            let p = GlobalLock(g) as *const u8;
            if p.is_null() {
                return None;
            }
            let v = std::slice::from_raw_parts(p, size).to_vec();
            let _ = GlobalUnlock(g);
            Some(v)
        })();
        let _ = CloseClipboard();
        r
    }
}

fn write_formats(items: &[(u32, Vec<u8>)]) -> bool {
    unsafe {
        if !open_clipboard(None) {
            return false;
        }
        let _ = EmptyClipboard();
        let mut ok = true;
        for (fmt, data) in items {
            let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, data.len()) else {
                ok = false;
                continue;
            };
            let p = GlobalLock(g) as *mut u8;
            if p.is_null() {
                ok = false;
                continue;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            let _ = GlobalUnlock(g);
            if SetClipboardData(*fmt, Some(HANDLE(g.0))).is_err() {
                ok = false;
            }
        }
        let _ = CloseClipboard();
        ok
    }
}

fn has_format(fmt: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(fmt).is_ok() }
}

fn read_hdrop_paths() -> Vec<PathBuf> {
    unsafe {
        if !open_clipboard(None) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Ok(h) = GetClipboardData(CF_HDROP) {
            let d = HDROP(h.0);
            let n = DragQueryFileW(d, u32::MAX, None);
            for i in 0..n {
                let len = DragQueryFileW(d, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                let got = DragQueryFileW(d, i, Some(&mut buf)) as usize;
                out.push(PathBuf::from(String::from_utf16_lossy(&buf[..got])));
            }
        }
        let _ = CloseClipboard();
        out
    }
}

fn hdrop_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let header = DROPFILES { pFiles: std::mem::size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
    let mut v = unsafe {
        std::slice::from_raw_parts(&header as *const _ as *const u8, std::mem::size_of::<DROPFILES>()).to_vec()
    };
    for p in paths {
        for u in p.to_string_lossy().encode_utf16() {
            v.extend_from_slice(&u.to_le_bytes());
        }
        v.extend_from_slice(&[0, 0]);
    }
    v.extend_from_slice(&[0, 0]);
    v
}

fn filetime(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map(|d| (d.as_secs() + 11_644_473_600) * 10_000_000).unwrap_or(0)
}

/// Descriptors for the host files being offered. Directories are walked (bounded).
fn describe(paths: &[PathBuf], max: usize) -> (Vec<FileDescriptor>, Vec<Option<PathBuf>>) {
    let mut descs = Vec::new();
    let mut files = Vec::new();
    fn walk(p: &PathBuf, rel: Option<String>, descs: &mut Vec<FileDescriptor>, files: &mut Vec<Option<PathBuf>>, max: usize) {
        if descs.len() >= max {
            return;
        }
        let Ok(md) = std::fs::metadata(p) else { return };
        let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else { return };
        if md.is_dir() {
            let mut d = FileDescriptor::new(name.clone()).with_attributes(ClipboardFileAttributes::DIRECTORY);
            if let Some(r) = &rel {
                d = d.with_relative_path(r.clone());
            }
            descs.push(d);
            files.push(None);
            let child_rel = match &rel {
                Some(r) => format!("{r}\\{name}"),
                None => name,
            };
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), Some(child_rel.clone()), descs, files, max);
                }
            }
        } else {
            let mut d = FileDescriptor::new(name)
                .with_attributes(ClipboardFileAttributes::ARCHIVE)
                .with_file_size(md.len());
            if let Ok(t) = md.modified() {
                d = d.with_last_write_time(filetime(t));
            }
            if let Some(r) = rel {
                d = d.with_relative_path(r);
            }
            descs.push(d);
            files.push(Some(p.clone()));
        }
    }
    for p in paths {
        walk(p, None, &mut descs, &mut files, max);
    }
    (descs, files)
}

// --- worker logic -------------------------------------------------------------

impl Worker {
    fn send(&self, m: ClipboardMessage) {
        if let Some(s) = &self.sender {
            let _ = s.send(ServerEvent::Clipboard(m));
        }
    }

    fn info(&self, m: String) {
        self.ui.event(UiEvent::Info(m));
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Ready => self.host_changed(),
            Cmd::RemoteCopy(formats) => self.remote_copy(&formats),
            Cmd::FormatDataRequest(f) => self.format_data_request(f),
            Cmd::FormatDataResponse { error, data } => self.format_data_response(error, data),
            Cmd::FileContentsRequest(r) => self.serve_file_contents(r),
            Cmd::FileContentsResponse { stream_id, error, data } => self.download_chunk(stream_id, error, data),
            Cmd::RemoteFileList(files, id) => self.start_download(files, id),
            Cmd::Quit => {}
        }
    }

    /// Host clipboard changed: tell the client what we have.
    fn host_changed(&mut self) {
        let seq = unsafe { GetClipboardSequenceNumber() };
        if seq == self.ignore_seq && seq != 0 {
            return; // our own write
        }
        if self.opts.files && has_format(CF_HDROP) {
            let paths = read_hdrop_paths();
            let (descs, files) = describe(&paths, transfer::MAX_FILES);
            if !descs.is_empty() {
                debug!(count = descs.len(), "offering host files to client");
                self.local_files = files;
                self.send(ClipboardMessage::SendInitiateFileCopy(descs));
                return;
            }
        }
        let mut formats = Vec::new();
        if has_format(CF_UNICODETEXT) {
            formats.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
        }
        if has_format(CF_DIB) {
            formats.push(ClipboardFormat::new(ClipboardFormatId::CF_DIB));
        }
        self.local_files.clear();
        self.send(ClipboardMessage::SendInitiateCopy(formats));
    }

    fn format_data_request(&mut self, f: ClipboardFormatId) {
        let fmt = match f {
            ClipboardFormatId::CF_UNICODETEXT => CF_UNICODETEXT,
            ClipboardFormatId::CF_DIB => CF_DIB,
            _ => {
                self.send(ClipboardMessage::SendFormatData(OwnedFormatDataResponse::new_error()));
                return;
            }
        };
        let resp = match read_format(fmt) {
            Some(d) if d.len() <= MAX_TEXT_BYTES * 2 => OwnedFormatDataResponse::new_data(d),
            _ => OwnedFormatDataResponse::new_error(),
        };
        self.send(ClipboardMessage::SendFormatData(resp));
    }

    fn remote_copy(&mut self, formats: &[ClipboardFormat]) {
        // A new remote clipboard cancels any unfinished download.
        if self.dl.take().is_some() {
            debug!("remote clipboard changed: download cancelled");
        }
        let files = formats.iter().find(|f| f.name() == Some(&ClipboardFormatName::FILE_LIST));
        if let (true, Some(f)) = (self.opts.files, files) {
            self.requested = None;
            self.send(ClipboardMessage::SendInitiatePaste(f.id()));
        } else if formats.iter().any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT) {
            self.requested = Some(Req::Text);
            self.send(ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT));
        } else if formats.iter().any(|f| f.id() == ClipboardFormatId::CF_DIB) {
            self.requested = Some(Req::Dib);
            self.send(ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_DIB));
        }
    }

    fn format_data_response(&mut self, error: bool, mut data: Vec<u8>) {
        let Some(req) = self.requested.take() else { return };
        if error || data.is_empty() || data.len() > MAX_TEXT_BYTES * 2 {
            return;
        }
        let fmt = match req {
            Req::Text => {
                if data.len() % 2 == 1 {
                    data.pop();
                }
                if data.len() < 2 || data[data.len() - 2..] != [0, 0] {
                    data.extend_from_slice(&[0, 0]);
                }
                CF_UNICODETEXT
            }
            Req::Dib => CF_DIB,
        };
        if write_formats(&[(fmt, data)]) {
            self.ignore_seq = unsafe { GetClipboardSequenceNumber() };
        }
    }

    // ---- host -> client files
    fn serve_file_contents(&mut self, r: FileContentsRequest) {
        let reply = |s: &Self, m| s.send(ClipboardMessage::SendFileContentsResponse(m));
        let path = usize::try_from(r.index).ok().and_then(|i| self.local_files.get(i)).and_then(|p| p.clone());
        let Some(path) = path else {
            return reply(self, FileContentsResponse::new_error(r.stream_id));
        };
        if r.flags.contains(FileContentsFlags::SIZE) {
            return match std::fs::metadata(&path) {
                Ok(m) => reply(self, FileContentsResponse::new_size_response(r.stream_id, m.len())),
                Err(_) => reply(self, FileContentsResponse::new_error(r.stream_id)),
            };
        }
        let want = r.requested_size.min(CHUNK * 4) as usize;
        let res = (|| -> std::io::Result<Vec<u8>> {
            let mut f = File::open(&path)?;
            f.seek(SeekFrom::Start(r.position))?;
            let mut buf = vec![0u8; want];
            let mut n = 0;
            while n < want {
                let k = f.read(&mut buf[n..])?;
                if k == 0 {
                    break;
                }
                n += k;
            }
            buf.truncate(n);
            Ok(buf)
        })();
        match res {
            Ok(b) => reply(self, FileContentsResponse::new_data_response(r.stream_id, b)),
            Err(e) => {
                warn!("reading {}: {e}", path.display());
                reply(self, FileContentsResponse::new_error(r.stream_id))
            }
        }
    }

    // ---- client -> host files
    fn start_download(&mut self, files: Vec<FileDescriptor>, clip_data_id: Option<u32>) {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let root = self.opts.download_dir.join(format!("received-{stamp}"));
        let plan = match transfer::plan(&files, &root, &self.opts.limits) {
            Ok(p) => p,
            Err(e) => {
                warn!("refusing file transfer: {e}");
                self.info(format!("File transfer refused: {e}"));
                return;
            }
        };
        if !plan.skipped.is_empty() {
            warn!(?plan.skipped, "skipped files with unsafe names");
        }
        if plan.entries.is_empty() {
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&root) {
            self.info(format!("Cannot create {}: {e}", root.display()));
            return;
        }
        for e in &plan.entries {
            if let Entry::Dir { path } = e {
                let _ = std::fs::create_dir_all(path);
            }
        }
        info!(files = plan.entries.len(), bytes = plan.total_bytes, "receiving files from client");
        self.info(format!("Receiving {} item(s) from client ({} KiB)", plan.entries.len(), plan.total_bytes / 1024));
        self.dl = Some(Download { plan, clip_data_id, cur: 0, pos: 0, out: None, stream_id: 0, outstanding: None, root });
        self.advance_download();
    }

    /// Open the next file (if needed) and request its next chunk, or finish.
    fn advance_download(&mut self) {
        loop {
            let Some(dl) = self.dl.as_mut() else { return };
            let Some(entry) = dl.plan.entries.get(dl.cur) else {
                return self.finish_download();
            };
            match entry {
                Entry::Dir { .. } => {
                    dl.cur += 1;
                    continue;
                }
                Entry::File { index, path, size } => {
                    if dl.out.is_none() {
                        match File::create(path) {
                            Ok(f) => dl.out = Some(f),
                            Err(e) => {
                                warn!("create {}: {e}", path.display());
                                dl.cur += 1;
                                dl.pos = 0;
                                continue;
                            }
                        }
                        dl.pos = 0;
                    }
                    if dl.pos >= *size {
                        dl.out = None;
                        dl.cur += 1;
                        continue;
                    }
                    let want = (*size - dl.pos).min(CHUNK as u64) as u32;
                    let stream_id = self.next_stream;
                    self.next_stream = self.next_stream.wrapping_add(1);
                    dl.stream_id = stream_id;
                    dl.outstanding = Some((stream_id, want));
                    let req = FileContentsRequest {
                        stream_id,
                        index: *index as i32,
                        flags: FileContentsFlags::RANGE,
                        position: dl.pos,
                        requested_size: want,
                        data_id: dl.clip_data_id,
                    };
                    self.send(ClipboardMessage::SendFileContentsRequest(req));
                    return;
                }
            }
        }
    }

    fn download_chunk(&mut self, stream_id: u32, error: bool, data: Vec<u8>) {
        let Some(dl) = self.dl.as_mut() else { return };
        let Some((expect, want)) = dl.outstanding else { return };
        if stream_id != expect {
            return;
        }
        dl.outstanding = None;
        if error || data.is_empty() || data.len() > want as usize {
            warn!("file transfer failed (error={error}, got {} of {want} bytes)", data.len());
            self.info("File transfer failed".into());
            self.dl = None;
            return;
        }
        let ok = dl.out.as_mut().map(|f| f.write_all(&data).is_ok()).unwrap_or(false);
        if !ok {
            self.info("File transfer failed: cannot write to disk".into());
            self.dl = None;
            return;
        }
        dl.pos += data.len() as u64;
        self.advance_download();
    }

    fn finish_download(&mut self) {
        let Some(dl) = self.dl.take() else { return };
        let bytes = hdrop_bytes(&dl.plan.top_level);
        if write_formats(&[(CF_HDROP, bytes)]) {
            self.ignore_seq = unsafe { GetClipboardSequenceNumber() };
        }
        info!(dir = %dl.root.display(), "file transfer complete");
        self.info(format!("Received {} KiB. Paste with Ctrl+V (saved in {})", dl.plan.total_bytes / 1024, dl.root.display()));
    }
}
