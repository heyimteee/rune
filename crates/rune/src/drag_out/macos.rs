//! `NSDraggingSource` for [`super::begin`]. The session starts inside winit's `mouseDragged:`
//! (which dispatches `CursorMoved` synchronously), so `NSApp.currentEvent` is the drag event.
//! Pasteboard types follow what Finder and System Settings' privacy lists accept for a file.
//!
//! A pure file drag passes each file's `NSURL` itself as the pasteboard writer
//! (`NSDraggingItem::initWithPasteboardWriter`), never a hand-built item carrying the file URL
//! as strings. Only a real `NSURL` writer makes AppKit write the canonical file-reference URL,
//! bridge the file's content UTI (`public.png`, `com.adobe.pdf`, …) into a Catalyst
//! `UIDropSession`/`NSItemProvider`, and issue the sandbox read extension sandboxed targets
//! (WhatsApp, Messages, Notes, Telegram) need to read the file — a string-only item gets none
//! of that, and a bare path attached as `public.utf8-plain-text` actively poisons the drag.

#![allow(unsafe_code)]

use super::{DragImage, DragItem, DragOperation, DragOutStart, DragOutcome, PasteboardWriterKind, macos_writer_plan, path_text};
use std::cell::{Cell, RefCell};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, sel,
    runtime::{AnyClass, AnyObject, NSObjectProtocol, ProtocolObject}};
use objc2_app_kit::{NSApplication, NSDragOperation, NSDraggingContext, NSDraggingFormation, NSDraggingItem,
    NSDraggingSession, NSDraggingSource, NSEvent, NSEventModifierFlags, NSEventType, NSImage,
    NSPasteboardItem, NSPasteboardTypeFileURL, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeURL,
    NSPasteboardType, NSPasteboardWriting, NSView, NSWindow};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_foundation::{NSArray, NSData, NSObject, NSPoint, NSRect, NSSize, NSString, NSURL};

type Done = Box<dyn FnOnce(DragOutcome)>;
type Muted = Vec<(Retained<NSWindow>, Retained<NSArray<NSPasteboardType>>)>;

struct Ivars {
    done: RefCell<Option<Done>>,
    mask: Cell<NSDragOperation>,
    /// The app's own windows are offered the drag too (`DragItem::within_app`).
    within_app: Cell<bool>,
    /// The app's windows that stop taking drops while this session runs, with the types each
    /// had registered.
    muted: RefCell<Muted>,
}

/// Runs the end callback, which must not unwind into AppKit.
fn report(done: Done, outcome: DragOutcome) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| done(outcome))).is_err() {
        eprintln!("rune: drag end callback panicked");
    }
}

impl Drop for Ivars {
    /// A session AppKit never ended (say, one started after the button was already up) still
    /// reports once, when the next drag replaces its source.
    fn drop(&mut self) {
        unmute(std::mem::take(self.muted.get_mut()));
        if let Some(done) = self.done.get_mut().take() { report(done, DragOutcome::Cancelled); }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RuneDragOutSource"]
    #[ivars = Ivars]
    struct Source;

    // SAFETY: `Source` inherits from `NSObject`, which implements `NSObjectProtocol`.
    unsafe impl NSObjectProtocol for Source {}

    // SAFETY: `Source` is `MainThreadOnly` and each method matches AppKit's `NSDraggingSource` selector ABI.
    unsafe impl NSDraggingSource for Source {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn mask(&self, _session: &NSDraggingSession, context: NSDraggingContext) -> NSDragOperation {
            mask_in(self.ivars().mask.get(), context, self.ivars().within_app.get())
        }
        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _point: NSPoint, operation: NSDragOperation) {
            unmute(std::mem::take(&mut *self.ivars().muted.borrow_mut()));
            let done = self.ivars().done.borrow_mut().take();
            if let Some(done) = done { report(done, outcome(operation)); }
        }
        #[unsafe(method(ignoreModifierKeysForDraggingSession:))]
        fn ignore_modifiers(&self, _session: &NSDraggingSession) -> bool { single(self.ivars().mask.get()) }
    }
);

thread_local! {
    // AppKit's session doesn't document retaining its source; one drag runs at a time, so the
    // newest source is kept until the next drag replaces it.
    static LIVE: RefCell<Option<Retained<Source>>> = const { RefCell::new(None) };
}

fn outcome(operation: NSDragOperation) -> DragOutcome {
    if operation.contains(NSDragOperation::Copy) { DragOutcome::Copied }
    else if operation.intersects(NSDragOperation::Move | NSDragOperation::Delete | NSDragOperation::Generic) { DragOutcome::Moved }
    else if operation.contains(NSDragOperation::Link) { DragOutcome::Linked }
    else { DragOutcome::Cancelled }
}

/// The operations the source offers: what the item allows, ignoring modifier keys.
/// `NSDragOperation::Generic` is deliberately never offered: some targets read a generic
/// operation as a move (or otherwise act on the source file), which would break the
/// copy-only promise a plain `DragItem` makes. Move/Link appear only when the item
/// explicitly allows them (`allow_move` / `operation`), and `outcome` still maps a
/// `Generic` result a target somehow returns to `Moved` rather than claiming a copy.
fn mask(item: &DragItem) -> NSDragOperation {
    [(DragOperation::Copy, NSDragOperation::Copy), (DragOperation::Move, NSDragOperation::Move), (DragOperation::Link, NSDragOperation::Link)]
        .into_iter().filter(|&(op, _)| item.offers(op)).fold(NSDragOperation::None, |m, (_, ns)| m | ns)
}

/// The app's own windows are offered nothing unless the item lets them take it: Rune windows
/// take no drops from their own drags by default.
fn mask_in(mask: NSDragOperation, context: NSDraggingContext, within_app: bool) -> NSDragOperation {
    if context == NSDraggingContext::WithinApplication && !within_app { NSDragOperation::None } else { mask }
}

/// Modifier keys pick among several offered operations (Cmd+Option for a link in Finder); with
/// one on offer they'd only turn the drop into a refusal.
fn single(mask: NSDragOperation) -> bool { mask.bits().count_ones() <= 1 }

/// winit's windows accept any file drag and answer Copy whatever the source offers, ignoring an
/// empty mask, so a drag let go over the app would end Copied without sliding back (and hand
/// the app its own file). The app's drop-taking windows stop taking drops for the session.
fn mute(mtm: MainThreadMarker) -> Muted {
    let winit_types = || NSArray::from_retained_slice(&[NSString::from_str("NSFilenamesPboardType")]);
    // SAFETY: window and delegate calls on the main thread. NSWindow answers
    // `registeredDraggedTypes` like NSView, though only NSView declares it; without it, the
    // types are winit's.
    unsafe {
        NSApplication::sharedApplication(mtm).windows().into_iter()
            .filter(|w| w.delegate().is_some_and(|d| d.respondsToSelector(sel!(draggingEntered:))))
            .filter_map(|w| {
                let types: Retained<NSArray<NSPasteboardType>> = if w.respondsToSelector(sel!(registeredDraggedTypes)) {
                    msg_send![&*w, registeredDraggedTypes]
                } else { winit_types() };
                if types.is_empty() { return None; }
                w.unregisterDraggedTypes();
                Some((w, types))
            })
            .collect()
    }
}

/// Gives the windows back exactly the drag types they had.
fn unmute(windows: Muted) {
    // `muted` is only filled on the main thread, and its owner, a main-thread-only source,
    // drops there.
    for (w, types) in windows { w.registerForDraggedTypes(&types); }
}

pub(super) fn begin(window: &winit::window::Window, start: DragOutStart, picture: Option<DragImage>, done: Done) {
    // The previous source drops first (reporting if it never ended, and giving back the drag
    // types it took), so this session's muting isn't undone. Outside the borrow: it reports.
    let previous = LIVE.with(|live| live.take());
    drop(previous);
    let Some(mtm) = MainThreadMarker::new() else { return done(DragOutcome::Cancelled) };
    let Some(view) = crate::platform::macos::content_view(window) else { return done(DragOutcome::Cancelled) };
    let Some(event) = drag_event(mtm, &view) else { return done(DragOutcome::Cancelled) };
    // SAFETY: AppKit calls on the main thread with live objects; the source outlives the
    // session through LIVE.
    unsafe {
        let (image, frame) = image_and_frame(&start, picture.as_ref());
        let writers = pasteboard_writers(&start);
        if writers.is_empty() { return done(DragOutcome::Cancelled); }
        // `writers` outlives the session creation below; each dragging item also retains its
        // writer, so the `NSURL`s stay alive for the whole drag through the item.
        let dragging: Vec<Retained<NSDraggingItem>> = writers.iter().enumerate().map(|(i, writer)| {
            let d = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer.protocol_object());
            // Extra files trail a little behind the first, as Finder stacks them.
            let offset = (i.min(4) as f64) * 3.0;
            let f = NSRect::new(NSPoint::new(frame.origin.x + offset, frame.origin.y + offset), frame.size);
            d.setDraggingFrame_contents(f, image.as_deref().map(|i| &**i as &AnyObject));
            d
        }).collect();
        // A drag the app's windows take leaves their drop registration alone.
        let within_app = start.item.drops_within_app();
        let muted = if within_app { Muted::new() } else { mute(mtm) };
        let source = mtm.alloc::<Source>().set_ivars(Ivars { done: RefCell::new(Some(done)), mask: Cell::new(mask(&start.item)), within_app: Cell::new(within_app), muted: RefCell::new(muted) });
        let source: Retained<Source> = msg_send![super(source), init];
        LIVE.with(|live| *live.borrow_mut() = Some(source.clone()));
        let session = view.beginDraggingSessionWithItems_event_source(&NSArray::from_retained_slice(&dragging), &event, ProtocolObject::from_ref(&*source));
        // A drop nowhere slides the image back over the element.
        session.setAnimatesToStartingPositionsOnCancelOrFail(true);
        session.setDraggingFormation(NSDraggingFormation::None);
    }
}

/// The mouse event the session starts from: the event being dispatched when it's a left-button
/// press or drag, else one synthesised at the pointer (an overlay's polled pointer runs outside
/// event dispatch).
fn drag_event(mtm: MainThreadMarker, view: &NSView) -> Option<Retained<NSEvent>> {
    let current = NSApplication::sharedApplication(mtm).currentEvent();
    if let Some(event) = &current {
        if matches!(event.r#type(), NSEventType::LeftMouseDragged | NSEventType::LeftMouseDown) { return current; }
    }
    // With the button already up, AppKit would never end the session.
    if NSEvent::pressedMouseButtons() & 1 == 0 { return None; }
    let window = view.window()?;
    let at = window.mouseLocationOutsideOfEventStream();
    let time = current.as_ref().map_or(0.0, |e| e.timestamp());
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseDragged, at, NSEventModifierFlags::empty(), time, window.windowNumber(), None, 0, 1, 1.0)
}

/// The drag image and where it starts, in the view's (flipped, top-left) points.
fn image_and_frame(start: &DragOutStart, picture: Option<&DragImage>) -> (Option<Retained<NSImage>>, NSRect) {
    // SAFETY: NSImage and NSWorkspace calls on the main thread (`begin`'s only caller context).
    unsafe {
        let [x, y, w, h] = start.rect;
        let image = picture.and_then(|p| {
            let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(p.png_data()))?;
            let natural = image.size();
            let [fx, fy, fw, fh] = p.frame(start.bounds, start.press, (natural.width as f32, natural.height as f32));
            // The frame's size scales the picture; setting it on the image too keeps a
            // high-resolution snapshot at its point size.
            image.setSize(NSSize::new(fw as f64, fh as f64));
            Some((image, NSRect::new(NSPoint::new(fx as f64, fy as f64), NSSize::new(fw as f64, fh as f64))))
        });
        if let Some((image, frame)) = image { return (Some(image), frame); }
        // No picture: the first file's Finder icon, else the element's outline only.
        let icon = start.item.paths().first().map(|path| {
            let workspace: Retained<AnyObject> = msg_send![objc2::class!(NSWorkspace), sharedWorkspace];
            let icon: Retained<NSImage> = msg_send![&workspace, iconForFile: &*NSString::from_str(&path_text(path))];
            icon.setSize(NSSize::new(64.0, 64.0));
            icon
        });
        match icon {
            Some(icon) => (Some(icon), NSRect::new(NSPoint::new(start.press.0 as f64 - 32.0, start.press.1 as f64 - 32.0), NSSize::new(64.0, 64.0))),
            None => (None, NSRect::new(NSPoint::new(x as f64, y as f64), NSSize::new(w.max(1.0) as f64, h.max(1.0) as f64))),
        }
    }
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    static kUTTagClassMIMEType: *const CFString;
    static kUTTypeData: *const CFString;
    fn UTTypeCreatePreferredIdentifierForTag(
        in_tag_class: *const CFString,
        in_tag: *const CFString,
        in_conforming_to_uti: *const CFString,
    ) -> *mut CFString;
}

/// Converts a MIME type string to a macOS Uniform Type Identifier (UTI) conforming to
/// `public.data`, following Chromium's pasteboard mapping: `UniformTypeIdentifiers`
/// `+[UTType typeWithMIMEType:conformingToType:]` when available, falling back to
/// CoreServices `UTTypeCreatePreferredIdentifierForTag(kUTTagClassMIMEType, ..., kUTTypeData)`
/// so unregistered MIME types still receive a deterministic `dyn.*` UTI.
fn mime_to_uti(mime: &str) -> Option<Retained<NSPasteboardType>> {
    mime_to_uti_uttype(mime).or_else(|| mime_to_uti_core_services(mime))
}

fn mime_to_uti_uttype(mime: &str) -> Option<Retained<NSPasteboardType>> {
    let cls = AnyClass::get(c"UTType")?;
    let ns_mime = NSString::from_str(mime);
    let data_id = NSString::from_str("public.data");
    // SAFETY: `UTType` is Apple's `UniformTypeIdentifiers` class; `typeWithIdentifier:` and
    // `typeWithMIMEType:conformingToType:` return a `UTType` or nil, and `identifier` returns
    // an `NSString`.
    unsafe {
        let data_type: Option<Retained<AnyObject>> = msg_send![cls, typeWithIdentifier: &*data_id];
        let ut: Option<Retained<AnyObject>> = msg_send![cls, typeWithMIMEType: &*ns_mime, conformingToType: data_type.as_deref()];
        let ut = ut?;
        let id: Retained<NSString> = msg_send![&ut, identifier];
        (id.length() > 0).then_some(id)
    }
}

fn mime_to_uti_core_services(mime: &str) -> Option<Retained<NSPasteboardType>> {
    let tag = CFString::from_str(mime);
    // SAFETY: `UTTypeCreatePreferredIdentifierForTag` follows the Create Rule, returning either
    // null or a +1 retained `CFString` which `CFRetained` releases on drop.
    let uti = unsafe {
        let raw = UTTypeCreatePreferredIdentifierForTag(
            kUTTagClassMIMEType,
            (&*tag) as *const CFString,
            kUTTypeData,
        );
        CFRetained::from_raw(std::ptr::NonNull::new(raw)?)
    };
    let s = uti.to_string();
    (!s.is_empty()).then(|| NSString::from_str(&s))
}

/// One pasteboard writer for a dragging item: a file's `NSURL` itself, or a hand-built item.
enum PasteboardWriter {
    FileUrl(Retained<NSURL>),
    Item(Retained<NSPasteboardItem>),
}

impl PasteboardWriter {
    fn protocol_object(&self) -> &ProtocolObject<dyn NSPasteboardWriting> {
        match self {
            Self::FileUrl(url) => ProtocolObject::from_ref(&**url),
            Self::Item(item) => ProtocolObject::from_ref(&**item),
        }
    }

    #[cfg(test)]
    fn retained_protocol_object(&self) -> Retained<ProtocolObject<dyn NSPasteboardWriting>> {
        match self {
            Self::FileUrl(url) => ProtocolObject::from_retained(url.clone()),
            Self::Item(item) => ProtocolObject::from_retained(item.clone()),
        }
    }
}

/// The writers for a drag, per [`super::macos_writer_plan`]: one `NSURL` writer per file for a
/// pure file drag (see the module docs for why a string item is not enough for sandboxed
/// targets), PNG/text/custom payloads on one trailing item for a mixed drag, and — only when
/// custom data replaces `public.file-url` / `public.url` — pasteboard items for the files
/// with the payload riding on the first, as before. Explicit custom entries take precedence
/// over built-in types that map to the same UTI. No writer here ever carries a bare file
/// path as `NSPasteboardTypeString` unless custom data overrode the file URL types and the
/// item is a legacy string item, preserving the old string fallback for that case only.
fn pasteboard_writers(start: &DragOutStart) -> Vec<PasteboardWriter> {
    // SAFETY: Foundation and AppKit pasteboard calls with live objects; AppKit's type
    // constants are immutable statics.
    unsafe {
        let item = &start.item;
        let custom: Vec<(Retained<NSPasteboardType>, &[u8])> = item
            .custom_data()
            .filter_map(|(mime, bytes)| Some((mime_to_uti(mime)?, bytes)))
            .collect();
        let overrides = |builtin: &NSPasteboardType| custom.iter().any(|(uti, _)| **uti == *builtin);
        let overrides_file_url = overrides(NSPasteboardTypeFileURL);
        let overrides_url = overrides(NSPasteboardTypeURL);
        let overrides_png = overrides(NSPasteboardTypePNG);
        let overrides_string = overrides(NSPasteboardTypeString);
        // `fileURLWithPath` (not the `isDirectory:` variant) stats the path, so a directory or
        // app bundle without a trailing slash is still a directory URL, and spaces/Unicode in
        // the path are percent-encoded by `NSURL` itself. Paths keep their given form: no
        // canonicalisation, which would resolve symlinks the caller may intend.
        let mut urls: Vec<Retained<NSURL>> = Vec::new();
        let mut texts: Vec<String> = Vec::new();
        for path in item.paths() {
            let text = path_text(path);
            let url = NSURL::fileURLWithPath(&NSString::from_str(&text));
            if url.absoluteString().is_some() {
                urls.push(url);
                texts.push(text);
            }
        }
        let attach_payload = |p: &NSPasteboardItem| {
            if let Some(png) = item.png_data() && !overrides_png {
                p.setData_forType(&NSData::with_bytes(png), NSPasteboardTypePNG);
            }
            if let Some(text) = item.plain_text() && !overrides_string {
                p.setString_forType(&NSString::from_str(text), NSPasteboardTypeString);
            }
            for (uti, bytes) in &custom {
                p.setData_forType(&NSData::with_bytes(bytes), uti);
            }
        };
        let plan = macos_writer_plan(urls.len(), item.png_data().is_some(), item.plain_text().is_some(), !custom.is_empty(), overrides_file_url || overrides_url);
        let mut out = Vec::new();
        let mut file_idx = 0usize;
        for kind in plan {
            match kind {
                PasteboardWriterKind::FileUrl => {
                    out.push(PasteboardWriter::FileUrl(urls[file_idx].clone()));
                    file_idx += 1;
                }
                PasteboardWriterKind::Item if (overrides_file_url || overrides_url) && file_idx < urls.len() => {
                    // Custom data replaced the file URL types: a string item for this file,
                    // with the payload riding on the first such item (legacy behaviour).
                    let p = NSPasteboardItem::new();
                    if let Some(url) = urls[file_idx].absoluteString() {
                        if file_idx > 0 || !overrides_file_url {
                            p.setString_forType(&url, NSPasteboardTypeFileURL);
                        }
                        if file_idx > 0 || !overrides_url {
                            p.setString_forType(&url, NSPasteboardTypeURL);
                        }
                    }
                    if item.plain_text().is_none() && (file_idx > 0 || !overrides_string) {
                        p.setString_forType(&NSString::from_str(&texts[file_idx]), NSPasteboardTypeString);
                    }
                    if file_idx == 0 { attach_payload(&p); }
                    out.push(PasteboardWriter::Item(p));
                    file_idx += 1;
                }
                PasteboardWriterKind::Item => {
                    // The payload item of a mixed drag, or the only item of a text/PNG/custom
                    // drag. It never gains a file's bare path as text.
                    let p = NSPasteboardItem::new();
                    attach_payload(&p);
                    out.push(PasteboardWriter::Item(p));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mask_offers_what_the_item_allows() {
        assert_eq!(mask(&DragItem::new()), NSDragOperation::Copy);
        assert_eq!(mask(&DragItem::new().allow_move()), NSDragOperation::Copy | NSDragOperation::Move);
        assert_eq!(mask(&DragItem::new().operation(DragOperation::Move)), NSDragOperation::Move);
        assert_eq!(mask(&DragItem::new().operation(DragOperation::Link).allow(DragOperation::Copy)), NSDragOperation::Link | NSDragOperation::Copy);
        // `Generic` is never offered: targets may treat it as a move, breaking copy-only.
        for item in [DragItem::new(), DragItem::new().allow_move(), DragItem::new().operation(DragOperation::Link)] {
            assert!(!mask(&item).contains(NSDragOperation::Generic), "Generic must never be offered");
        }
    }

    #[test]
    fn nothing_is_offered_to_the_apps_own_windows() {
        let m = NSDragOperation::Copy | NSDragOperation::Link;
        assert_eq!(mask_in(m, NSDraggingContext::OutsideApplication, false), m);
        assert_eq!(mask_in(m, NSDraggingContext::WithinApplication, false), NSDragOperation::None);
        // `DragItem::within_app` offers the app's own windows the same operations.
        assert_eq!(mask_in(m, NSDraggingContext::WithinApplication, true), m);
        assert_eq!(mask_in(m, NSDraggingContext::OutsideApplication, true), m);
    }

    #[test]
    fn modifier_keys_only_count_when_several_operations_are_offered() {
        assert!(single(mask(&DragItem::new())));
        assert!(!single(mask(&DragItem::new().allow(DragOperation::Link))));
        assert!(!single(mask(&DragItem::new().allow_move())));
    }

    #[test]
    fn operations_map_to_outcomes() {
        assert_eq!(outcome(NSDragOperation::Copy), DragOutcome::Copied);
        assert_eq!(outcome(NSDragOperation::Move), DragOutcome::Moved);
        assert_eq!(outcome(NSDragOperation::Delete), DragOutcome::Moved);
        assert_eq!(outcome(NSDragOperation::Generic), DragOutcome::Moved);
        assert_eq!(outcome(NSDragOperation::Link), DragOutcome::Linked);
        assert_eq!(outcome(NSDragOperation::None), DragOutcome::Cancelled);
    }

    fn ivars(log: &std::rc::Rc<RefCell<Vec<DragOutcome>>>) -> Ivars {
        let log = log.clone();
        Ivars { done: RefCell::new(Some(Box::new(move |o| log.borrow_mut().push(o)))), mask: Cell::new(NSDragOperation::Copy), within_app: Cell::new(false), muted: RefCell::default() }
    }

    #[test]
    fn a_session_that_never_ended_reports_cancelled_once_on_drop() {
        let log = std::rc::Rc::default();
        drop(ivars(&log));
        assert_eq!(*log.borrow(), [DragOutcome::Cancelled]);
    }

    #[test]
    fn an_ended_session_does_not_report_again_on_drop() {
        let log = std::rc::Rc::default();
        let ivars = ivars(&log);
        let done = ivars.done.borrow_mut().take().unwrap();
        report(done, DragOutcome::Copied);
        drop(ivars);
        assert_eq!(*log.borrow(), [DragOutcome::Copied]);
    }

    #[test]
    fn a_panicking_end_callback_does_not_unwind() {
        report(Box::new(|_| panic!("boom")), DragOutcome::Cancelled);
    }

    #[test]
    fn mime_to_uti_maps_standard_and_custom_types() {
        assert_eq!(mime_to_uti("image/png").map(|s| s.to_string()).as_deref(), Some("public.png"));
        assert_eq!(mime_to_uti("text/html").map(|s| s.to_string()).as_deref(), Some("public.html"));
        let gnome_a = mime_to_uti("x-special/gnome-copied-files").expect("gnome UTI").to_string();
        let gnome_b = mime_to_uti("x-special/gnome-copied-files").expect("deterministic UTI").to_string();
        assert_eq!(gnome_a, gnome_b, "dynamic UTI must be deterministic");
        assert!(gnome_a.starts_with("dyn."), "unregistered MIME should synthesize dyn.* UTI, got {gnome_a}");
        let kde = mime_to_uti("application/x-kde-cutselection").expect("kde UTI").to_string();
        assert!(kde.starts_with("dyn."), "got {kde}");
        assert_ne!(gnome_a, kde);
        let uri_list = mime_to_uti("text/uri-list").expect("uri-list UTI").to_string();
        assert!(!uri_list.is_empty());
    }

    fn start_for(item: DragItem) -> DragOutStart {
        DragOutStart { path: "row".into(), item, rect: [0.0, 0.0, 100.0, 24.0], bounds: [0.0, 0.0, 100.0, 24.0], press: (10.0, 10.0) }
    }

    #[test]
    fn pure_files_use_one_nsurl_writer_per_file() {
        let writers = pasteboard_writers(&start_for(DragItem::new().file("/tmp/with space/café.txt")));
        assert_eq!(writers.len(), 1, "a pure file drag has no trailing text item");
        match &writers[0] {
            PasteboardWriter::FileUrl(url) => {
                let s = url.absoluteString().expect("file URL").to_string();
                assert!(s.starts_with("file:///tmp/with%20space/"), "spaces percent-encode, got {s}");
                assert!(s.ends_with(".txt") && !s.contains(' '), "got {s}");
            }
            PasteboardWriter::Item(_) => panic!("a pure file drag must use the NSURL writer, not a string item"),
        }
        let writers = pasteboard_writers(&start_for(DragItem::new().file("/tmp/a.txt").file("/tmp/b.txt").file("/tmp/c.txt")));
        assert_eq!(writers.len(), 3);
        for (writer, expected) in writers.iter().zip(["/tmp/a.txt", "/tmp/b.txt", "/tmp/c.txt"]) {
            match writer {
                PasteboardWriter::FileUrl(url) => assert_eq!(url.absoluteString().expect("file URL").to_string(), format!("file://{expected}")),
                PasteboardWriter::Item(_) => panic!("every file of a multi-file drag must be an NSURL writer"),
            }
        }
    }

    #[test]
    fn text_only_and_mixed_drags_use_a_pasteboard_item_for_the_payload() {
        // SAFETY: `NSPasteboardTypeString` / `NSPasteboardTypeFileURL` are immutable statics.
        unsafe {
            let writers = pasteboard_writers(&start_for(DragItem::new().text("hello")));
            assert_eq!(writers.len(), 1);
            match &writers[0] {
                PasteboardWriter::Item(p) => assert_eq!(p.stringForType(NSPasteboardTypeString).map(|s| s.to_string()).as_deref(), Some("hello")),
                PasteboardWriter::FileUrl(_) => panic!("a text-only drag must use a pasteboard item"),
            }
            let writers = pasteboard_writers(&start_for(DragItem::new().file("/tmp/a.txt").text("hello")));
            assert_eq!(writers.len(), 2, "mixed drag: NSURL writer plus a text item");
            assert!(matches!(writers[0], PasteboardWriter::FileUrl(_)));
            match &writers[1] {
                PasteboardWriter::Item(p) => {
                    assert_eq!(p.stringForType(NSPasteboardTypeString).map(|s| s.to_string()).as_deref(), Some("hello"));
                    assert!(p.stringForType(NSPasteboardTypeFileURL).is_none(), "the text item carries no file URL");
                }
                PasteboardWriter::FileUrl(_) => panic!("the text payload must ride on a pasteboard item"),
            }
        }
    }

    #[test]
    fn pasteboard_writers_round_trip_custom_mime_data_on_private_pasteboard() {
        let Some(pb) = crate::platform::macos::test_pasteboard::unique() else { return };
        let item = DragItem::new()
            .data("text/uri-list", "sftp://host/file.txt\r\n")
            .data("x-special/gnome-copied-files", "copy\nsftp://host/file.txt")
            .data("application/x-kde-cutselection", b"0".as_slice())
            .data("application/x-rune-test-id", b"drag-42".as_slice());
        let writers = pasteboard_writers(&start_for(item));
        assert_eq!(writers.len(), 1);
        assert!(matches!(writers[0], PasteboardWriter::Item(_)));
        let objects: Vec<Retained<ProtocolObject<dyn objc2_app_kit::NSPasteboardWriting>>> =
            writers.iter().map(|w| w.retained_protocol_object()).collect();
        pb.clearContents();
        assert!(pb.writeObjects(&NSArray::from_retained_slice(&objects)));
        for (mime, expected) in [
            ("text/uri-list", b"sftp://host/file.txt\r\n".as_slice()),
            ("x-special/gnome-copied-files", b"copy\nsftp://host/file.txt".as_slice()),
            ("application/x-kde-cutselection", b"0".as_slice()),
            ("application/x-rune-test-id", b"drag-42".as_slice()),
        ] {
            let uti = mime_to_uti(mime).expect("UTI");
            let got = pb.dataForType(&uti).expect("round-tripped data").to_vec();
            assert_eq!(got, expected, "mismatch for {mime} ({uti})");
        }
    }

    #[test]
    fn pasteboard_writers_let_custom_data_override_builtin_png_on_the_payload_item() {
        let Some(pb) = crate::platform::macos::test_pasteboard::unique() else { return };
        let item = DragItem::new()
            .file("/tmp/first.txt")
            .file("/tmp/second.txt")
            .png(b"builtin-png".as_slice())
            .data("image/png", b"override-png".as_slice())
            .data("application/x-kde-cutselection", b"0".as_slice());
        let writers = pasteboard_writers(&start_for(item));
        // Both files stay NSURL writers (sandbox extension intact); the custom payload —
        // including the PNG override — rides on one trailing pasteboard item.
        assert_eq!(writers.len(), 3);
        assert!(matches!(writers[0], PasteboardWriter::FileUrl(_)));
        assert!(matches!(writers[1], PasteboardWriter::FileUrl(_)));
        assert!(matches!(writers[2], PasteboardWriter::Item(_)));
        let objects: Vec<Retained<ProtocolObject<dyn objc2_app_kit::NSPasteboardWriting>>> =
            writers.iter().map(|w| w.retained_protocol_object()).collect();
        pb.clearContents();
        assert!(pb.writeObjects(&NSArray::from_retained_slice(&objects)));
        let written = pb.pasteboardItems().expect("pasteboard items");
        assert_eq!(written.count(), 3);
        let first = written.objectAtIndex(0);
        let second = written.objectAtIndex(1);
        let payload = written.objectAtIndex(2);
        let kde_uti = mime_to_uti("application/x-kde-cutselection").expect("kde UTI");
        // SAFETY: `NSPasteboardTypePNG` and `NSPasteboardTypeFileURL` are immutable AppKit statics.
        unsafe {
            assert_eq!(payload.dataForType(NSPasteboardTypePNG).map(|d| d.to_vec()), Some(b"override-png".to_vec()));
            assert_eq!(payload.dataForType(&kde_uti).map(|d| d.to_vec()), Some(b"0".to_vec()));
            assert!(first.stringForType(NSPasteboardTypeFileURL).is_some());
            assert!(second.stringForType(NSPasteboardTypeFileURL).is_some());
            assert!(first.dataForType(&kde_uti).is_none(), "custom data rides on the payload item only");
            assert!(first.dataForType(NSPasteboardTypePNG).is_none(), "the PNG override is not on a file writer");
        }
    }
}
