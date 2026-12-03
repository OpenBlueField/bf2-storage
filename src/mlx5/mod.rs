//! The RDMA device on the DPU (`mlx5_0`), through rdma-core: firmware commands
//! and objects (DEVX), and the verbs resources the data path uses.
//!
//! All calls go through `shim.c`. Every resource keeps the ones it depends on
//! alive (`Arc`), so they are torn down in a valid order whatever order Rust
//! drops them in.

pub mod prm;

use std::ffi::{c_char, c_int, c_void, CString};
use std::io;
use std::ptr::NonNull;
use std::sync::Arc;

#[allow(non_camel_case_types)]
type ptr = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Wc {
    pub wr_id: u64,
    pub status: u32,
    pub opcode: u32,
    pub byte_len: u32,
    pub vendor_err: u32,
}

extern "C" {
    fn bf2s_open(name: *const c_char) -> ptr;
    fn bf2s_close(ctx: ptr) -> c_int;
    fn bf2s_general_cmd(ctx: ptr, inp: *const u8, inlen: usize, out: *mut u8, outlen: usize) -> c_int;
    fn bf2s_obj_create(ctx: ptr, inp: *const u8, inlen: usize, out: *mut u8, outlen: usize) -> ptr;
    fn bf2s_obj_modify(obj: ptr, inp: *const u8, inlen: usize, out: *mut u8, outlen: usize) -> c_int;
    fn bf2s_obj_query(obj: ptr, inp: *const u8, inlen: usize, out: *mut u8, outlen: usize) -> c_int;
    fn bf2s_obj_destroy(obj: ptr) -> c_int;
    fn bf2s_evch_create(ctx: ptr) -> ptr;
    fn bf2s_evch_fd(ch: ptr) -> c_int;
    fn bf2s_evch_subscribe(ch: ptr, obj: ptr, event: u16, cookie: u64) -> c_int;
    fn bf2s_evch_read(ch: ptr, cookie: *mut u64) -> c_int;
    fn bf2s_evch_destroy(ch: ptr);
    fn bf2s_pd_alloc(ctx: ptr) -> ptr;
    fn bf2s_pd_free(pd: ptr) -> c_int;
    fn bf2s_pd_num(pd: ptr, pdn: *mut u32) -> c_int;
    fn bf2s_mr_reg(pd: ptr, addr: *mut u8, len: usize) -> ptr;
    fn bf2s_mr_lkey(mr: ptr) -> u32;
    fn bf2s_mr_dereg(mr: ptr) -> c_int;
    fn bf2s_cc_create(ctx: ptr) -> ptr;
    fn bf2s_cc_fd(cc: ptr) -> c_int;
    fn bf2s_cc_destroy(cc: ptr) -> c_int;
    fn bf2s_cc_take(cc: ptr) -> c_int;
    fn bf2s_cq_create(ctx: ptr, cqe: c_int, cc: ptr) -> ptr;
    fn bf2s_cq_destroy(cq: ptr) -> c_int;
    fn bf2s_cq_arm(cq: ptr) -> c_int;
    fn bf2s_cq_poll(cq: ptr, wc: *mut Wc, n: c_int) -> c_int;
    fn bf2s_qp_create(
        pd: ptr,
        send_cq: ptr,
        recv_cq: ptr,
        max_send_wr: u32,
        max_recv_wr: u32,
        max_send_sge: u32,
        max_inline: u32,
    ) -> ptr;
    fn bf2s_qp_num(qp: ptr) -> u32;
    fn bf2s_qp_destroy(qp: ptr) -> c_int;
    fn bf2s_qp_modify(qp: ptr, inp: *const u8, inlen: usize, out: *mut u8, outlen: usize) -> c_int;
    fn bf2s_post_recv(qp: ptr, wr_id: u64, addr: u64, len: u32, lkey: u32) -> c_int;
    fn bf2s_post_rdma(qp: ptr, wr_id: u64, write: c_int, laddr: u64, len: u32, lkey: u32, raddr: u64, rkey: u32)
        -> c_int;
    fn bf2s_post_send_inline(qp: ptr, wr_id: u64, data: *const u8, len: u32) -> c_int;
}

/// A failed call, with the firmware's status and syndrome when it got that far.
fn fw_err(what: &str, out: &[u8]) -> String {
    let e = io::Error::last_os_error();
    match prm::status(out) {
        (0, 0) => format!("{what}: {e}"),
        (s, syn) => format!("{what}: {e} (firmware status 0x{s:x}, syndrome 0x{syn:08x})"),
    }
}

fn os_err(what: &str) -> String {
    format!("{what}: {}", io::Error::last_os_error())
}

fn nonnull(p: ptr, what: &str) -> Result<NonNull<c_void>, String> {
    NonNull::new(p).ok_or_else(|| os_err(what))
}

macro_rules! handle {
    ($name:ident) => {
        // SAFETY: rdma-core objects may be used from any thread; libmlx5 locks
        // queue pairs internally. A CQ is only ever polled by its owner.
        unsafe impl Send for $name {}
        unsafe impl Sync for $name {}
    };
}

/// An opened `mlx5_0` with DEVX enabled.
pub struct Context {
    raw: NonNull<c_void>,
}
handle!(Context);

impl Context {
    pub fn open(name: &str) -> Result<Arc<Context>, String> {
        let c = CString::new(name).map_err(|_| "bad device name".to_string())?;
        // SAFETY: c is a valid C string for the duration of the call.
        let raw = unsafe { bf2s_open(c.as_ptr()) };
        let raw = nonnull(raw, &format!("open {name} (is mlx5_ib loaded?)"))?;
        Ok(Arc::new(Context { raw }))
    }

    fn p(&self) -> ptr {
        self.raw.as_ptr()
    }

    /// A firmware command that creates nothing.
    pub fn cmd(&self, what: &str, inp: &[u8], out: &mut [u8]) -> Result<(), String> {
        // SAFETY: valid buffers of the given lengths.
        match unsafe { bf2s_general_cmd(self.p(), inp.as_ptr(), inp.len(), out.as_mut_ptr(), out.len()) } {
            0 => Ok(()),
            _ => Err(fw_err(what, out)),
        }
    }

    /// A firmware command that creates an object; the object is destroyed on drop.
    pub fn create(self: &Arc<Self>, what: &str, inp: &[u8], out: &mut [u8]) -> Result<DevxObj, String> {
        // SAFETY: valid buffers of the given lengths.
        let raw = unsafe { bf2s_obj_create(self.p(), inp.as_ptr(), inp.len(), out.as_mut_ptr(), out.len()) };
        let raw = NonNull::new(raw).ok_or_else(|| fw_err(what, out))?;
        Ok(DevxObj { raw, _ctx: self.clone() })
    }

    pub fn event_channel(self: &Arc<Self>) -> Result<EventChannel, String> {
        // SAFETY: valid context.
        let raw = nonnull(unsafe { bf2s_evch_create(self.p()) }, "create DEVX event channel")?;
        Ok(EventChannel { raw, _ctx: self.clone() })
    }

    pub fn alloc_pd(self: &Arc<Self>) -> Result<Arc<Pd>, String> {
        // SAFETY: valid context.
        let raw = nonnull(unsafe { bf2s_pd_alloc(self.p()) }, "allocate PD")?;
        let mut pdn = 0u32;
        // SAFETY: raw is a PD; pdn is writable.
        if unsafe { bf2s_pd_num(raw.as_ptr(), &mut pdn) } != 0 {
            // SAFETY: freeing the PD we just allocated.
            unsafe { bf2s_pd_free(raw.as_ptr()) };
            return Err(os_err("query PD number"));
        }
        Ok(Arc::new(Pd { raw, pdn, _ctx: self.clone() }))
    }

    pub fn comp_channel(self: &Arc<Self>) -> Result<Arc<CompChannel>, String> {
        // SAFETY: valid context.
        let raw = nonnull(unsafe { bf2s_cc_create(self.p()) }, "create completion channel")?;
        Ok(Arc::new(CompChannel { raw, _ctx: self.clone() }))
    }

    pub fn create_cq(self: &Arc<Self>, entries: u32, channel: Option<&Arc<CompChannel>>) -> Result<Arc<Cq>, String> {
        let cc = channel.map_or(std::ptr::null_mut(), |c| c.raw.as_ptr());
        // SAFETY: valid context and (optional) channel.
        let raw = nonnull(unsafe { bf2s_cq_create(self.p(), entries as c_int, cc) }, "create CQ")?;
        Ok(Arc::new(Cq { raw, _channel: channel.cloned(), _ctx: self.clone() }))
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: every dependent object holds an Arc, so none is left.
        unsafe { bf2s_close(self.p()) };
    }
}

/// A firmware object created through DEVX.
pub struct DevxObj {
    raw: NonNull<c_void>,
    _ctx: Arc<Context>,
}
handle!(DevxObj);

impl DevxObj {
    fn p(&self) -> ptr {
        self.raw.as_ptr()
    }

    pub fn modify(&self, what: &str, inp: &[u8], out: &mut [u8]) -> Result<(), String> {
        // SAFETY: valid object and buffers.
        match unsafe { bf2s_obj_modify(self.p(), inp.as_ptr(), inp.len(), out.as_mut_ptr(), out.len()) } {
            0 => Ok(()),
            _ => Err(fw_err(what, out)),
        }
    }

    pub fn query(&self, what: &str, inp: &[u8], out: &mut [u8]) -> Result<(), String> {
        // SAFETY: valid object and buffers.
        match unsafe { bf2s_obj_query(self.p(), inp.as_ptr(), inp.len(), out.as_mut_ptr(), out.len()) } {
            0 => Ok(()),
            _ => Err(fw_err(what, out)),
        }
    }
}

impl Drop for DevxObj {
    fn drop(&mut self) {
        // SAFETY: we own the object.
        unsafe { bf2s_obj_destroy(self.p()) };
    }
}

/// Delivers firmware events (OBJECT_CHANGE on the device object) on a file descriptor.
pub struct EventChannel {
    raw: NonNull<c_void>,
    _ctx: Arc<Context>,
}
handle!(EventChannel);

impl EventChannel {
    pub fn fd(&self) -> c_int {
        // SAFETY: valid channel.
        unsafe { bf2s_evch_fd(self.raw.as_ptr()) }
    }

    pub fn subscribe(&self, obj: &DevxObj, event: u16, cookie: u64) -> Result<(), String> {
        // SAFETY: valid channel and object.
        match unsafe { bf2s_evch_subscribe(self.raw.as_ptr(), obj.p(), event, cookie) } {
            0 => Ok(()),
            _ => Err(os_err("subscribe to firmware events")),
        }
    }

    /// Drain every pending event; returns how many there were.
    pub fn drain(&self) -> Result<usize, String> {
        let mut n = 0;
        loop {
            let mut cookie = 0u64;
            // SAFETY: valid channel; cookie is writable.
            match unsafe { bf2s_evch_read(self.raw.as_ptr(), &mut cookie) } {
                1 => n += 1,
                0 => return Ok(n),
                _ => return Err(os_err("read firmware event")),
            }
        }
    }
}

impl Drop for EventChannel {
    fn drop(&mut self) {
        // SAFETY: we own the channel.
        unsafe { bf2s_evch_destroy(self.raw.as_ptr()) };
    }
}

pub struct Pd {
    raw: NonNull<c_void>,
    pdn: u32,
    _ctx: Arc<Context>,
}
handle!(Pd);

impl Pd {
    pub fn number(&self) -> u32 {
        self.pdn
    }
}

impl Drop for Pd {
    fn drop(&mut self) {
        // SAFETY: MRs and QPs hold an Arc<Pd>, so none is left.
        unsafe { bf2s_pd_free(self.raw.as_ptr()) };
    }
}

/// Page-aligned memory registered for RDMA.
pub struct Buffer {
    mem: NonNull<u8>,
    len: usize,
    mr: NonNull<c_void>,
    lkey: u32,
    _pd: Arc<Pd>,
}
handle!(Buffer);

impl Buffer {
    const ALIGN: usize = 4096;

    pub fn new(pd: &Arc<Pd>, len: usize) -> Result<Buffer, String> {
        let layout = std::alloc::Layout::from_size_align(len.max(1), Self::ALIGN).map_err(|e| e.to_string())?;
        // SAFETY: non-zero size.
        let mem = NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) }).ok_or("out of memory")?;
        // SAFETY: mem is valid for len bytes for the life of the Buffer.
        let mr = unsafe { bf2s_mr_reg(pd.raw.as_ptr(), mem.as_ptr(), len) };
        let Some(mr) = NonNull::new(mr) else {
            let e = os_err("register memory");
            // SAFETY: allocated above with this layout.
            unsafe { std::alloc::dealloc(mem.as_ptr(), layout) };
            return Err(e);
        };
        // SAFETY: valid MR.
        let lkey = unsafe { bf2s_mr_lkey(mr.as_ptr()) };
        Ok(Buffer { mem, len, mr, lkey, _pd: pd.clone() })
    }

    pub fn lkey(&self) -> u32 {
        self.lkey
    }

    pub fn addr(&self, offset: usize) -> u64 {
        self.mem.as_ptr() as u64 + offset as u64
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: valid for len bytes. The hardware writes into it only between
        // posting a request and seeing its completion, and callers read it only
        // after the completion.
        unsafe { std::slice::from_raw_parts(self.mem.as_ptr(), self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as above; &mut self makes the borrow exclusive on our side.
        unsafe { std::slice::from_raw_parts_mut(self.mem.as_ptr(), self.len) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: we own the MR and the allocation.
        unsafe {
            bf2s_mr_dereg(self.mr.as_ptr());
            std::alloc::dealloc(self.mem.as_ptr(), std::alloc::Layout::from_size_align_unchecked(self.len.max(1), Self::ALIGN));
        }
    }
}

/// Wakes a thread (through a file descriptor) when an armed CQ gets a completion.
pub struct CompChannel {
    raw: NonNull<c_void>,
    _ctx: Arc<Context>,
}
handle!(CompChannel);

impl CompChannel {
    pub fn fd(&self) -> c_int {
        // SAFETY: valid channel.
        unsafe { bf2s_cc_fd(self.raw.as_ptr()) }
    }

    /// Consume pending notifications (the CQs must be re-armed afterwards).
    pub fn drain(&self) -> Result<(), String> {
        loop {
            // SAFETY: valid channel.
            match unsafe { bf2s_cc_take(self.raw.as_ptr()) } {
                1 => continue,
                0 => return Ok(()),
                _ => return Err(os_err("read completion event")),
            }
        }
    }
}

impl Drop for CompChannel {
    fn drop(&mut self) {
        // SAFETY: CQs using it hold an Arc, so none is left.
        unsafe { bf2s_cc_destroy(self.raw.as_ptr()) };
    }
}

pub struct Cq {
    raw: NonNull<c_void>,
    _channel: Option<Arc<CompChannel>>,
    _ctx: Arc<Context>,
}
handle!(Cq);

impl Cq {
    /// Request a notification on the channel for the next completion.
    pub fn arm(&self) -> Result<(), String> {
        // SAFETY: valid CQ.
        match unsafe { bf2s_cq_arm(self.raw.as_ptr()) } {
            0 => Ok(()),
            _ => Err(os_err("arm CQ")),
        }
    }

    /// Up to `wc.len()` (at most 16) completions.
    pub fn poll(&self, wc: &mut [Wc]) -> Result<usize, String> {
        // SAFETY: valid CQ; wc has room for the count passed.
        let n = unsafe { bf2s_cq_poll(self.raw.as_ptr(), wc.as_mut_ptr(), wc.len().min(16) as c_int) };
        if n < 0 {
            return Err(os_err("poll CQ"));
        }
        Ok(n as usize)
    }
}

impl Drop for Cq {
    fn drop(&mut self) {
        // SAFETY: QPs using it hold an Arc, so none is left.
        unsafe { bf2s_cq_destroy(self.raw.as_ptr()) };
    }
}

pub struct QpCaps {
    pub max_send_wr: u32,
    pub max_recv_wr: u32,
    pub max_send_sge: u32,
    pub max_inline: u32,
}

/// A reliable-connected queue pair.
pub struct Qp {
    raw: NonNull<c_void>,
    num: u32,
    _send_cq: Arc<Cq>,
    _recv_cq: Arc<Cq>,
    _pd: Arc<Pd>,
}
handle!(Qp);

impl Qp {
    pub fn new(pd: &Arc<Pd>, send_cq: &Arc<Cq>, recv_cq: &Arc<Cq>, caps: QpCaps) -> Result<Qp, String> {
        // SAFETY: valid PD and CQs, kept alive by the Arcs we store.
        let raw = unsafe {
            bf2s_qp_create(
                pd.raw.as_ptr(),
                send_cq.raw.as_ptr(),
                recv_cq.raw.as_ptr(),
                caps.max_send_wr,
                caps.max_recv_wr,
                caps.max_send_sge,
                caps.max_inline,
            )
        };
        let raw = nonnull(raw, "create QP")?;
        // SAFETY: valid QP.
        let num = unsafe { bf2s_qp_num(raw.as_ptr()) };
        Ok(Qp { raw, num, _send_cq: send_cq.clone(), _recv_cq: recv_cq.clone(), _pd: pd.clone() })
    }

    pub fn num(&self) -> u32 {
        self.num
    }

    fn p(&self) -> ptr {
        self.raw.as_ptr()
    }

    /// A raw firmware state transition (RST2INIT etc.).
    pub fn modify(&self, what: &str, inp: &[u8]) -> Result<(), String> {
        let mut out = [0u8; 16];
        // SAFETY: valid QP and buffers.
        match unsafe { bf2s_qp_modify(self.p(), inp.as_ptr(), inp.len(), out.as_mut_ptr(), out.len()) } {
            0 => Ok(()),
            _ => Err(fw_err(what, &out)),
        }
    }

    pub fn post_recv(&self, wr_id: u64, buf: &Buffer, offset: usize, len: u32) -> Result<(), String> {
        // SAFETY: the range lies in a registered buffer that outlives the request
        // (owners drop the QP before its buffers).
        match unsafe { bf2s_post_recv(self.p(), wr_id, buf.addr(offset), len, buf.lkey()) } {
            0 => Ok(()),
            _ => Err(os_err("post receive")),
        }
    }

    /// RDMA READ (host -> `buf`) or WRITE (`buf` -> host) of `len` bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn post_rdma(
        &self,
        wr_id: u64,
        write: bool,
        buf: &Buffer,
        offset: usize,
        len: u32,
        remote: u64,
        rkey: u32,
    ) -> Result<(), String> {
        // SAFETY: as for post_recv.
        match unsafe { bf2s_post_rdma(self.p(), wr_id, write as c_int, buf.addr(offset), len, buf.lkey(), remote, rkey) } {
            0 => Ok(()),
            _ => Err(os_err(if write { "post RDMA write" } else { "post RDMA read" })),
        }
    }

    pub fn post_send_inline(&self, wr_id: u64, data: &[u8]) -> Result<(), String> {
        // SAFETY: inline data is copied into the work request before the call returns.
        match unsafe { bf2s_post_send_inline(self.p(), wr_id, data.as_ptr(), data.len() as u32) } {
            0 => Ok(()),
            _ => Err(os_err("post send")),
        }
    }
}

impl Drop for Qp {
    fn drop(&mut self) {
        // SAFETY: we own the QP.
        unsafe { bf2s_qp_destroy(self.p()) };
    }
}
