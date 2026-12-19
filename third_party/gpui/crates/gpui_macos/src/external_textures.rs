//! Textures owned by someone else, imported into Metal from the IOSurface they
//! live in. See [`gpui::external_texture`].

use std::ffi::c_void;
use std::{mem, ptr};

use foreign_types::ForeignType as _;
use gpui::external_texture::{ExternalGpuTexture, ExternalReadLease, ExternalTextureDescriptor};
use metal::MTLPixelFormat;
use objc::{msg_send, sel, sel_impl};

/// How many frames an import is kept without being drawn. It has to outlast a
/// producer that alternates between a few surfaces, and no more than that: an
/// import keeps its surface's memory.
const MAX_IDLE_FRAMES: u64 = 8;

/// The imported textures, one per surface, kept between frames.
#[derive(Default)]
pub(crate) struct ExternalTextures {
    imports: Vec<Import>,
    /// Counts the frames encoded.
    frame: u64,
    /// The leases on what the frame being encoded reads.
    leases: Vec<ExternalReadLease>,
}

struct Import {
    buffer_id: u64,
    texture: metal::Texture,
    last_drawn: u64,
}

impl ExternalTextures {
    /// The texture `handle` shows now, for the frame being encoded. `None` when
    /// there is none yet, or it cannot be imported.
    pub(crate) fn texture(
        &mut self,
        device: &metal::DeviceRef,
        handle: &dyn ExternalGpuTexture,
    ) -> Option<metal::Texture> {
        let buffer_id = handle.buffer_id()?;
        let known = self
            .imports
            .iter_mut()
            .find(|import| import.buffer_id == buffer_id);
        let texture = match known {
            Some(import) => {
                import.last_drawn = self.frame;
                import.texture.clone()
            }
            None => {
                let texture = import_texture(device, &handle.descriptor()?)?;
                self.imports.push(Import {
                    buffer_id,
                    texture: texture.clone(),
                    last_drawn: self.frame,
                });
                texture
            }
        };
        self.leases.extend(handle.read_lease());
        Some(texture)
    }

    /// End the frame being encoded: drop the imports left idle and return the
    /// leases to hold until the GPU has finished it.
    pub(crate) fn finish_frame(&mut self) -> Vec<ExternalReadLease> {
        let frame = self.frame;
        self.imports
            .retain(|import| frame - import.last_drawn < MAX_IDLE_FRAMES);
        self.frame += 1;
        mem::take(&mut self.leases)
    }
}

fn import_texture(
    device: &metal::DeviceRef,
    descriptor: &ExternalTextureDescriptor,
) -> Option<metal::Texture> {
    let ExternalTextureDescriptor::IoSurface {
        surface,
        width,
        height,
    } = descriptor
    else {
        log::error!("an external texture came in a form Metal cannot import");
        return None;
    };
    let texture_descriptor = metal::TextureDescriptor::new();
    texture_descriptor.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
    texture_descriptor.set_width(u64::from(*width));
    texture_descriptor.set_height(u64::from(*height));
    texture_descriptor.set_usage(metal::MTLTextureUsage::ShaderRead);
    let surface: *const c_void = ptr::from_ref(&**surface).cast();
    // SAFETY: the selector is MTLDevice's, with the argument types it declares:
    // an object, an IOSurfaceRef and an NSUInteger. Both objects outlive the
    // call, and the texture retains the surface.
    let texture: *mut metal::MTLTexture = unsafe {
        msg_send![device, newTextureWithDescriptor: &*texture_descriptor iosurface: surface plane: 0u64]
    };
    if texture.is_null() {
        log::error!("Metal could not import a {width}x{height} IOSurface");
        return None;
    }
    // SAFETY: not null, and a `new...` method returns an object its caller
    // owns, which is what `Texture` releases when dropped.
    Some(unsafe { metal::Texture::from_ptr(texture) })
}
