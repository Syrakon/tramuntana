/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Sharing an offscreen framebuffer with Metal through IOSurfaces: what the
//! dma-buf export in [`crate::rendering_context`] is on Linux.
//!
//! The framebuffer itself is a plain GL texture, which Metal cannot see. Each
//! frame is copied on the GPU into one of a small ring of IOSurfaces, and the
//! embedder samples that one. See
//! [`OffscreenRenderingContext::export_framebuffer_io_surface`].
//!
//! [`OffscreenRenderingContext::export_framebuffer_io_surface`]:
//!     crate::rendering_context::OffscreenRenderingContext::export_framebuffer_io_surface

use std::ffi::{CStr, c_void};
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cgl::{CGLErrorString, CGLGetCurrentContext, CGLTexImageIOSurface2D, kCGLNoError};
use dpi::PhysicalSize;
use gleam::gl::{self, Gl};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString};
use objc2_io_surface::{
    IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow, kIOSurfaceHeight,
    kIOSurfacePixelFormat, kIOSurfaceWidth,
};

/// One surface on screen and one to write the next frame into.
const RING_LEN: usize = 2;

/// How long every surface may stay leased before one is written anyway, so a
/// consumer that never gives its lease back cannot freeze the page.
const BUSY_TIMEOUT: Duration = Duration::from_millis(250);

const BYTES_PER_PIXEL: u32 = 4;

/// `kCVPixelFormatType_32BGRA`, the four-character code `BGRA`.
const PIXEL_FORMAT_BGRA: i32 = i32::from_be_bytes(*b"BGRA");

/// Names each surface for its whole life, across every ring of the process.
static NEXT_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

/// Why a framebuffer was not exported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoSurfaceExportError {
    /// Every surface of the ring is still leased by the consumer. The
    /// framebuffer is untouched: export again on a later frame.
    Busy,
    /// The export is not available, or failed; the cause is logged.
    Unavailable,
}

/// A retained IOSurface that can be held by any thread.
#[derive(Clone, Debug)]
pub struct SharedIoSurface(CFRetained<IOSurfaceRef>);

// SAFETY: an IOSurface is a reference-counted kernel object made to be shared
// between threads and processes. Retaining and releasing it is atomic, as for
// every Core Foundation object, and its functions may be called from any
// thread. Its pixels are only touched by the GPU; the fence and the lease order
// those accesses.
unsafe impl Send for SharedIoSurface {}
// SAFETY: as above.
unsafe impl Sync for SharedIoSurface {}

impl SharedIoSurface {
    /// The surface, retained once more for the caller.
    pub fn retained(&self) -> CFRetained<IOSurfaceRef> {
        self.0.clone()
    }
}

/// Keeps a surface from being written again while any clone of it is alive.
/// The ring counts them.
#[derive(Clone, Debug)]
pub struct IoSurfaceLease {
    _readers: Arc<()>,
}

/// A frame in an IOSurface: BGRA, its first row the bottom one, as GL has it.
#[derive(Debug)]
pub struct IoSurfaceHandle {
    /// Names the surface, not the frame: the same one comes back every few
    /// frames with the same id.
    pub buffer_id: u64,
    pub surface: SharedIoSurface,
    pub width: u32,
    pub height: u32,
    /// Hold a clone while the GPU may be reading the surface.
    pub lease: IoSurfaceLease,
}

/// The ring of one framebuffer, or why there is none.
#[derive(Default)]
pub(crate) enum RingSlot {
    #[default]
    Empty,
    Ready(Ring),
    /// Building a ring of this size failed.
    Failed(PhysicalSize<u32>),
}

impl RingSlot {
    /// Whether the GPU has finished writing the frame in `handle`. The GL
    /// context of the ring must be current.
    pub(crate) fn is_written(&mut self, handle: &IoSurfaceHandle) -> bool {
        let RingSlot::Ready(ring) = self else {
            return true;
        };
        let gl = &ring.gl;
        ring.buffers
            .iter_mut()
            .find(|buffer| buffer.id == handle.buffer_id)
            // A surface of a ring that is gone has no fence left to ask.
            .is_none_or(|buffer| buffer.is_written(gl))
    }
}

pub(crate) struct Ring {
    gl: Rc<dyn Gl>,
    size: PhysicalSize<u32>,
    buffers: Vec<Buffer>,
    /// Where to start looking for a free surface.
    next: usize,
    /// Since when every surface has been leased.
    busy_since: Option<Instant>,
}

struct Buffer {
    id: u64,
    surface: SharedIoSurface,
    texture: gl::GLuint,
    framebuffer: gl::GLuint,
    /// Signals when the last copy into the surface is done. Null once it has.
    fence: gl::GLsync,
    /// Its clones are the leases.
    readers: Arc<()>,
}

impl Buffer {
    fn is_written(&mut self, gl: &Rc<dyn Gl>) -> bool {
        if self.fence.is_null() {
            return true;
        }
        match gl.client_wait_sync(self.fence, 0, 0) {
            gl::TIMEOUT_EXPIRED => return false,
            gl::WAIT_FAILED => log::warn!("IOSurface export: asking for a fence failed"),
            _ => {},
        }
        self.drop_fence(gl);
        true
    }

    fn drop_fence(&mut self, gl: &Rc<dyn Gl>) {
        if !self.fence.is_null() {
            gl.delete_sync(self.fence);
            self.fence = ptr::null();
        }
    }
}

impl Ring {
    /// The GL context must be current.
    fn new(gl: Rc<dyn Gl>, size: PhysicalSize<u32>) -> Option<Self> {
        let mut ring = Ring {
            gl,
            size,
            buffers: Vec::with_capacity(RING_LEN),
            next: 0,
            busy_since: None,
        };
        for _ in 0..RING_LEN {
            // On failure, dropping the ring deletes the buffers it has.
            ring.add_buffer()?;
        }
        log::debug!(
            "IOSurface export: built a ring of {RING_LEN} of {}x{}",
            size.width,
            size.height
        );
        Some(ring)
    }

    fn add_buffer(&mut self) -> Option<()> {
        let surface = create_surface(self.size)?;
        let gl = &self.gl;
        let texture = *gl.gen_textures(1).first()?;
        let framebuffer = *gl.gen_framebuffers(1).first()?;
        gl.bind_texture(gl::TEXTURE_RECTANGLE, texture);
        let bound = bind_to_texture(&surface, self.size);
        gl.bind_texture(gl::TEXTURE_RECTANGLE, 0);
        gl.bind_framebuffer(gl::FRAMEBUFFER, framebuffer);
        gl.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            gl::TEXTURE_RECTANGLE,
            texture,
            0,
        );
        let status = gl.check_frame_buffer_status(gl::FRAMEBUFFER);
        gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
        self.buffers.push(Buffer {
            id: NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            surface: SharedIoSurface(surface),
            texture,
            framebuffer,
            fence: ptr::null(),
            readers: Arc::new(()),
        });
        if let Err(error) = bound {
            log::warn!("IOSurface export: binding a surface to GL failed: {error}");
            return None;
        }
        if status != gl::FRAMEBUFFER_COMPLETE {
            log::warn!("IOSurface export: the framebuffer is not complete: {status:#x}");
            return None;
        }
        Some(())
    }

    /// The index of a surface nothing reads, or `None` while they are all
    /// leased, unless that has gone on for [`BUSY_TIMEOUT`].
    fn pick(&mut self) -> Option<usize> {
        let len = self.buffers.len();
        let free = (0..len)
            .map(|k| (self.next + k) % len)
            .find(|&i| Arc::strong_count(&self.buffers[i].readers) == 1);
        let index = match free {
            Some(index) => index,
            None => {
                let since = *self.busy_since.get_or_insert_with(Instant::now);
                if since.elapsed() < BUSY_TIMEOUT {
                    return None;
                }
                log::warn!(
                    "IOSurface export: every surface still leased after {BUSY_TIMEOUT:?}; \
                     writing into one the consumer may be reading"
                );
                self.next
            },
        };
        self.busy_since = None;
        self.next = (index + 1) % len;
        Some(index)
    }
}

impl Drop for Ring {
    // The consumer's own references keep the surfaces it still shows alive.
    fn drop(&mut self) {
        for buffer in &mut self.buffers {
            buffer.drop_fence(&self.gl);
            self.gl.delete_framebuffers(&[buffer.framebuffer]);
            self.gl.delete_textures(&[buffer.texture]);
        }
    }
}

fn create_surface(size: PhysicalSize<u32>) -> Option<CFRetained<IOSurfaceRef>> {
    let width = i32::try_from(size.width).ok()?;
    let height = i32::try_from(size.height).ok()?;
    let row = usize::try_from(size.width.checked_mul(BYTES_PER_PIXEL)?).ok()?;
    // SAFETY: the keys are constants the IOSurface framework exports, valid for
    // the life of the process.
    let (keys, row) = unsafe {
        (
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ],
            IOSurfaceRef::align_property(kIOSurfaceBytesPerRow, row),
        )
    };
    let values = [
        CFNumber::new_i32(width),
        CFNumber::new_i32(height),
        CFNumber::new_i32(BYTES_PER_PIXEL as i32),
        CFNumber::new_i32(i32::try_from(row).ok()?),
        CFNumber::new_i32(PIXEL_FORMAT_BGRA),
    ];
    let properties = CFDictionary::<CFString, CFNumber>::from_slices(
        &keys,
        &values.each_ref().map(|value| &**value),
    );
    // SAFETY: every key is an IOSurface property that takes a CFNumber.
    let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) };
    if surface.is_none() {
        log::warn!("IOSurface export: no surface of {width}x{height}");
    }
    surface
}

/// Make `surface` the storage of the texture bound to `GL_TEXTURE_RECTANGLE`,
/// the only target GL takes one on.
fn bind_to_texture(surface: &IOSurfaceRef, size: PhysicalSize<u32>) -> Result<(), String> {
    // SAFETY: the caller has made a GL context current, which is the one asked
    // for here. GL retains the surface for as long as the texture uses it, and
    // the size and format are the ones it was created with.
    let error = unsafe {
        CGLTexImageIOSurface2D(
            CGLGetCurrentContext(),
            gl::TEXTURE_RECTANGLE,
            gl::RGBA,
            size.width as i32,
            size.height as i32,
            gl::BGRA,
            gl::UNSIGNED_INT_8_8_8_8_REV,
            ptr::from_ref(surface).cast::<c_void>().cast_mut(),
            0,
        )
    };
    if error == kCGLNoError {
        return Ok(());
    }
    // SAFETY: CGL returns a static, null-terminated string for every error.
    let message = unsafe { CStr::from_ptr(CGLErrorString(error)) };
    Err(message.to_string_lossy().into_owned())
}

/// Copy `source_fbo`, of `size`, into a free surface of the ring in `slot`,
/// which is rebuilt if the size changed. The GL context must be current.
pub(crate) fn blit_and_export(
    slot: &mut RingSlot,
    size: PhysicalSize<u32>,
    source_fbo: gl::GLuint,
    gl: &Rc<dyn Gl>,
) -> Result<IoSurfaceHandle, IoSurfaceExportError> {
    let current = match slot {
        RingSlot::Empty => false,
        RingSlot::Ready(ring) => ring.size == size,
        RingSlot::Failed(failed) if *failed == size => {
            return Err(IoSurfaceExportError::Unavailable);
        },
        RingSlot::Failed(_) => false,
    };
    if !current {
        // Free the old ring before allocating its replacement.
        *slot = RingSlot::Empty;
        *slot = match Ring::new(gl.clone(), size) {
            Some(ring) => RingSlot::Ready(ring),
            None => RingSlot::Failed(size),
        };
    }
    let RingSlot::Ready(ring) = slot else {
        return Err(IoSurfaceExportError::Unavailable);
    };

    let index = ring.pick().ok_or(IoSurfaceExportError::Busy)?;
    let buffer = &mut ring.buffers[index];
    let (width, height) = (size.width as i32, size.height as i32);
    gl.bind_framebuffer(gl::READ_FRAMEBUFFER, source_fbo);
    gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, buffer.framebuffer);
    gl.blit_framebuffer(
        0,
        0,
        width,
        height,
        0,
        0,
        width,
        height,
        gl::COLOR_BUFFER_BIT,
        gl::NEAREST,
    );
    gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
    buffer.drop_fence(gl);
    buffer.fence = gl.fence_sync(gl::SYNC_GPU_COMMANDS_COMPLETE, 0);
    if buffer.fence.is_null() {
        // Nothing to ask later, so wait here.
        gl.finish();
    } else {
        // Without it the copy, and so the fence, might never reach the GPU.
        gl.flush();
    }

    Ok(IoSurfaceHandle {
        buffer_id: buffer.id,
        surface: buffer.surface.clone(),
        width: size.width,
        height: size.height,
        lease: IoSurfaceLease {
            _readers: buffer.readers.clone(),
        },
    })
}
