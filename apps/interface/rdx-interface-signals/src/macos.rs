//! macOS: NSWorkspace's accessibility display options, the application's effective appearance
//! and the control accent colour. macOS has no forced colours, system colour scheme or
//! system-wide text size, so those stay `None`.

use std::ptr::NonNull;
use std::sync::Arc;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{
    NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication, NSColor, NSColorSpace,
    NSSystemColorsDidChangeNotification, NSWorkspace,
    NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification,
};
use objc2_foundation::{
    NSArray, NSNotification, NSNotificationCenter, NSNotificationName, NSOperationQueue,
};

use crate::Reading;

pub(crate) fn read() -> Reading {
    // NSWorkspace's accessibility display options: readable from any thread, no permission.
    let workspace = NSWorkspace::sharedWorkspace();
    let mut reading = Reading {
        increased_contrast: Some(workspace.accessibilityDisplayShouldIncreaseContrast()),
        reduce_motion: Some(workspace.accessibilityDisplayShouldReduceMotion()),
        reduce_transparency: Some(workspace.accessibilityDisplayShouldReduceTransparency()),
        ..Reading::default()
    };
    if let Some(mtm) = MainThreadMarker::new() {
        if let Some(application) = existing_application(mtm) {
            read_appearance(&application, &mut reading);
        }
        reading.accent = accent();
    }
    reading
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    /// AppKit's application global: null until something makes the shared application.
    static NSApp: *mut AnyObject;
}

/// The application, where one was made. `NSApplication::sharedApplication` would make a plain
/// NSApplication where none exists, and GPUI's own application class, made after it, then
/// fails: so the appearance is read only inside a running app.
fn existing_application(mtm: MainThreadMarker) -> Option<Retained<NSApplication>> {
    // SAFETY: a plain read of AppKit's global on the main thread, which is where AppKit sets it.
    let application = unsafe { (&raw const NSApp).read_volatile() };
    (!application.is_null()).then(|| NSApplication::sharedApplication(mtm))
}

/// The raw appearance name, and dark or light as AppKit itself matches it. GPUI maps a name it
/// does not know to Light; `bestMatchFromAppearancesWithNames` places the accessibility
/// variants (`NSAppearanceNameAccessibilityHighContrastDarkAqua` and the like) with their base.
fn read_appearance(application: &NSApplication, reading: &mut Reading) {
    let appearance = application.effectiveAppearance();
    reading.appearance_name = Some(appearance.name().to_string());
    // SAFETY: AppKit's appearance-name constants, immutable NSStrings.
    let (aqua, dark_aqua) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
    let names = NSArray::from_slice(&[aqua, dark_aqua]);
    reading.dark = appearance
        .bestMatchFromAppearancesWithNames(&names)
        .map(|best| best.isEqualToString(dark_aqua));
}

/// The control accent colour in sRGB, or `None` when it cannot be expressed there.
fn accent() -> Option<u32> {
    let srgb =
        NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    crate::rgb_from_unit(
        srgb.redComponent(),
        srgb.greenComponent(),
        srgb.blueComponent(),
    )
}

/// Observers on NSWorkspace's centre (accessibility display options) and the default centre
/// (system colours, which carry the accent), delivered on the main queue and removed on drop.
pub(crate) struct Watch {
    observers: Vec<Observer>,
}

/// A centre and the token it returned for one observer.
type Observer = (
    Retained<NSNotificationCenter>,
    Retained<ProtocolObject<dyn NSObjectProtocol>>,
);

pub(crate) fn watch(on_change: Arc<dyn Fn() + Send + Sync>) -> std::io::Result<Watch> {
    // SAFETY: AppKit's notification-name constants, immutable NSStrings.
    let (display_options, system_colours) = unsafe {
        (
            NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification,
            NSSystemColorsDidChangeNotification,
        )
    };
    let workspace_center = NSWorkspace::sharedWorkspace().notificationCenter();
    let default_center = NSNotificationCenter::defaultCenter();
    let observers = vec![
        observe(workspace_center, display_options, on_change.clone()),
        observe(default_center, system_colours, on_change),
    ];
    Ok(Watch { observers })
}

fn observe(
    center: Retained<NSNotificationCenter>,
    name: &NSNotificationName,
    on_change: Arc<dyn Fn() + Send + Sync>,
) -> Observer {
    let block = RcBlock::new(move |_: NonNull<NSNotification>| on_change());
    let queue = NSOperationQueue::mainQueue();
    // SAFETY: no sender filter (`obj` None), and the block takes the notification and ignores
    // it. The block owns only an `Arc<dyn Fn() + Send + Sync>`, so nothing it holds is tied to a
    // thread, and the centre runs it on the main queue.
    let observer = unsafe {
        center.addObserverForName_object_queue_usingBlock(Some(name), None, Some(&queue), &block)
    };
    (center, observer)
}

impl Drop for Watch {
    fn drop(&mut self) {
        for (center, observer) in self.observers.drain(..) {
            let observer: &AnyObject = observer.as_ref();
            // SAFETY: the token is one this centre returned from addObserverForName.
            unsafe { center.removeObserver(observer) };
        }
    }
}
