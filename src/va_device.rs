// Prefer VA-API decoders that run on the same GPU as the GTK GL context.
//
// The va plugin registers one set of decoders per DRM render node. The first
// node gets the plain names (vah264dec), the others get names like
// varenderD129h264dec and a rank one lower. On a machine with two GPUs the
// first node therefore always wins, even when GTK renders on the other one.
// Frames then cannot be shared as DMABuf and get mapped through the CPU on
// their way to GL, which is slow and fails on some drivers ("Failed to upload
// buffer"). Raising decoders on the GL device to PRIMARY + 1 and lowering
// those on other GPUs to MARGINAL makes decodebin3 pick a decoder on the GL
// device first, then a software decoder.

extern crate gstreamer as gst;
extern crate gtk4 as gtk;

use gst::prelude::*;
use gtk::gdk;
use gtk::prelude::*;

lazy_static! {
    static ref CAT: gst::DebugCategory =
        gst::DebugCategory::new("glide", gst::DebugColorFlags::empty(), Some("Glide video player"));
}

pub fn prefer_va_decoders_on_gl_device(gl_context: &gdk::GLContext) {
    let Some(display) = DrawContextExt::display(gl_context) else {
        return;
    };
    let Some(gl_node) = gl_render_node(&display) else {
        gst::info!(CAT, "GL render node unknown, keeping VA decoder ranks");
        return;
    };
    gst::info!(CAT, "GL renders on {}", gl_node);

    for factory in gst::ElementFactory::factories_with_type(gst::ElementFactoryType::DECODER, gst::Rank::NONE) {
        if factory.plugin_name().as_deref() != Some("va") {
            continue;
        }
        // Creating the element does not open the device; device-path is a
        // per-class value.
        let Ok(element) = factory.create().build() else {
            continue;
        };
        if element.find_property("device-path").is_none() {
            continue;
        }
        let device_path = element.property::<Option<String>>("device-path");
        if device_path.as_deref() == Some(gl_node.as_str()) {
            // Decoders on any node but the first are registered one rank
            // lower (PRIMARY for H.264), which ties with avdec_h264, and the
            // tie goes to avdec_h264 by name. Give them the first node's rank.
            if factory.rank() < gst::Rank::PRIMARY + 1 {
                gst::info!(CAT, "Raising rank of {} on {} to primary+1", factory.name(), gl_node);
                factory.set_rank(gst::Rank::PRIMARY + 1);
            }
            continue;
        }
        gst::info!(
            CAT,
            "Lowering rank of {} on {} to marginal",
            factory.name(),
            device_path.as_deref().unwrap_or("unknown device")
        );
        factory.set_rank(gst::Rank::MARGINAL);
    }
}

#[cfg(feature = "wayland")]
fn wayland_egl_display(display: &gdk::Display) -> Option<khronos_egl::Display> {
    display.downcast_ref::<gdk4_wayland::WaylandDisplay>()?.egl_display()
}

#[cfg(feature = "x11egl")]
fn x11_egl_display(display: &gdk::Display) -> Option<khronos_egl::Display> {
    display.downcast_ref::<gdk4_x11::X11Display>()?.egl_display()
}

// Ask EGL which DRM render node (e.g. /dev/dri/renderD129) backs GTK's
// EGLDisplay. Needs EGL_EXT_device_query and EGL_EXT_device_drm_render_node.
#[cfg(any(feature = "wayland", feature = "x11egl"))]
fn gl_render_node(display: &gdk::Display) -> Option<String> {
    use std::ffi::{c_char, c_void, CStr};

    const EGL_EXTENSIONS: i32 = 0x3055;
    const EGL_DEVICE_EXT: i32 = 0x322C;
    const EGL_DRM_RENDER_NODE_FILE_EXT: i32 = 0x3377;

    type QueryDisplayAttribExt = unsafe extern "system" fn(*mut c_void, i32, *mut isize) -> u32;
    type QueryDeviceStringExt = unsafe extern "system" fn(*mut c_void, i32) -> *const c_char;

    let egl_display: Option<khronos_egl::Display> = None;
    #[cfg(feature = "wayland")]
    let egl_display = egl_display.or_else(|| wayland_egl_display(display));
    #[cfg(feature = "x11egl")]
    let egl_display = egl_display.or_else(|| x11_egl_display(display));
    let egl_display = egl_display?;

    let egl = khronos_egl::Instance::new(khronos_egl::Static);

    // eglGetProcAddress may hand out stubs for unsupported extensions, so
    // check the extension strings before calling anything.
    let client_extensions = egl.query_string(None, EGL_EXTENSIONS).ok()?.to_string_lossy();
    if !client_extensions
        .split(' ')
        .any(|e| e == "EGL_EXT_device_query" || e == "EGL_EXT_device_base")
    {
        return None;
    }

    // SAFETY: both pointers come from eglGetProcAddress for the functions
    // named, and are cast to the prototypes in the EGL_EXT_device_query spec.
    let (query_display_attrib, query_device_string) = unsafe {
        (
            std::mem::transmute::<extern "system" fn(), QueryDisplayAttribExt>(
                egl.get_proc_address("eglQueryDisplayAttribEXT")?,
            ),
            std::mem::transmute::<extern "system" fn(), QueryDeviceStringExt>(
                egl.get_proc_address("eglQueryDeviceStringEXT")?,
            ),
        )
    };

    let mut device: isize = 0;
    // SAFETY: egl_display is GTK's initialized EGLDisplay; device is a valid
    // out pointer.
    if unsafe { query_display_attrib(egl_display.as_ptr(), EGL_DEVICE_EXT, &mut device) } == 0 || device == 0 {
        return None;
    }
    let device = device as *mut c_void;

    let device_string = |name: i32| -> Option<String> {
        // SAFETY: device is a valid EGLDeviceEXT; the returned string is
        // owned by EGL and checked for NULL before use.
        let s = unsafe { query_device_string(device, name) };
        (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
    };

    if !device_string(EGL_EXTENSIONS)?
        .split(' ')
        .any(|e| e == "EGL_EXT_device_drm_render_node")
    {
        return None;
    }
    device_string(EGL_DRM_RENDER_NODE_FILE_EXT)
}

#[cfg(not(any(feature = "wayland", feature = "x11egl")))]
fn gl_render_node(_display: &gdk::Display) -> Option<String> {
    None
}
