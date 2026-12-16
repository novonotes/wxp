use novonotes_run_loop::{RunLoop, RunLoopGuard};
use send_wrapper::SendWrapper;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use wry::WebView;

use crate::keyboard::KeyboardRouting;
use crate::page_load::PageLoadMonitor;
use crate::{Error, Rect, Result};

#[cfg(windows)]
mod parent_wheel;

struct NativeWebView {
    // Remove the parent subclass before wry destroys the child window.
    #[cfg(windows)]
    parent_wheel: std::cell::OnceCell<Option<parent_wheel::ParentWheel>>,
    view: WebView,
}

/// UI-thread owner of a native WebView.
///
/// `WxpWebView` owns the native WebView lifetime and is intentionally `!Send + !Sync`.
/// Cloneable, cross-thread operations are exposed through [`WebViewDispatch`].
pub struct WxpWebView {
    // The native WebView still lives behind SendWrapper because WebViewDispatch must be able to
    // carry a weak handle across threads. Direct access remains confined to this module.
    inner: Arc<SendWrapper<NativeWebView>>,
    page_load: PageLoadMonitor,
    // Keep the process-wide run loop bound while the native WebView exists. Field order is
    // intentional: `inner` must be dropped before this guard releases the run loop binding.
    _run_loop_guard: RunLoopGuard,
    // Keep the owner !Send + !Sync so native WebView lifetime never moves away from the UI thread.
    _not_send_sync: PhantomData<Rc<()>>,
}

/// Thread-safe handle for posting operations to a [`WxpWebView`].
///
/// This handle does not keep the WebView alive. If the owner has been dropped, post methods return
/// [`Error::WebViewClosed`]. A successful post means the operation was accepted for dispatch, not
/// that the native WebView operation has completed. The native WebView stays private so callers can
/// keep this handle across threads without gaining direct access to the UI-thread-only object.
///
/// The API is intentionally post/enqueue based instead of blocking for completion. Plugin hosts can
/// call plugin code while also waiting on their UI thread, so a send-and-wait WebView API would make
/// host-driven deadlocks easy to create.
#[derive(Clone)]
pub struct WebViewDispatch {
    // Weak ownership keeps this handle Send + Sync without making it a hidden lifetime owner.
    inner: Weak<SendWrapper<NativeWebView>>,
}

struct AbandonedPostCleanup<C: FnOnce() + Send + 'static> {
    callback: Option<C>,
}

impl<C: FnOnce() + Send + 'static> AbandonedPostCleanup<C> {
    fn new(callback: C) -> Self {
        Self {
            callback: Some(callback),
        }
    }

    fn run(&mut self) {
        if let Some(callback) = self.callback.take() {
            callback();
        }
    }

    fn disarm(&mut self) {
        self.callback = None;
    }
}

impl<C: FnOnce() + Send + 'static> Drop for AbandonedPostCleanup<C> {
    fn drop(&mut self) {
        self.run();
    }
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<WebViewDispatch>;
};

impl std::fmt::Debug for WxpWebView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WxpWebView").finish()
    }
}

impl std::fmt::Debug for WebViewDispatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebViewDispatch").finish()
    }
}

impl WxpWebView {
    /// Creates a new WebView owner.
    pub(crate) fn new(webview: WebView, page_load: PageLoadMonitor) -> Result<Self> {
        if !RunLoop::is_run_loop_thread() {
            return Err(Error::RunLoopNotInitialized);
        }
        let run_loop_guard = RunLoop::init().map_err(|_| Error::RunLoopNotInitialized)?;
        Ok(Self {
            inner: Arc::new(SendWrapper::new(NativeWebView {
                #[cfg(windows)]
                parent_wheel: std::cell::OnceCell::new(),
                view: webview,
            })),
            page_load,
            _run_loop_guard: run_loop_guard,
            _not_send_sync: PhantomData,
        })
    }

    /// Returns a handle for reading how far the page has loaded.
    pub fn page_load_monitor(&self) -> PageLoadMonitor {
        self.page_load.clone()
    }

    /// Returns a thread-safe dispatch handle for this WebView.
    pub fn dispatch(&self) -> WebViewDispatch {
        WebViewDispatch {
            // Dispatch handles intentionally do not prolong the native WebView lifetime.
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub fn set_keyboard_routing(&self, routing: KeyboardRouting) -> Result<()> {
        set_keyboard_routing_for_wry_webview(&self.inner.view, routing).map_err(Into::into)
    }
}

#[cfg(target_os = "macos")]
fn set_keyboard_routing_for_wry_webview(
    webview: &WebView,
    routing: KeyboardRouting,
) -> std::result::Result<(), wry::Error> {
    use wry::WebViewExtMacOS;

    // Keep raw native access inside this owner so wxp can expose a stable routing policy
    // without leaking wry's platform extension traits through its public API.
    webview.set_keyboard_event_routing(routing.macos_routing())
}

#[cfg(windows)]
fn set_keyboard_routing_for_wry_webview(
    webview: &WebView,
    routing: KeyboardRouting,
) -> std::result::Result<(), wry::Error> {
    use wry::WebViewExtWindows;

    // WebView2 creation can complete after this call, so the wry backend stores the policy
    // and installs it once the controller and child HWNDs exist.
    webview.set_keyboard_event_routing(routing.windows_routing())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn set_keyboard_routing_for_wry_webview(
    _webview: &WebView,
    _routing: KeyboardRouting,
) -> std::result::Result<(), wry::Error> {
    Ok(())
}

impl WebViewDispatch {
    /// Posts a keyboard routing update to the WebView's run loop.
    pub fn post_set_keyboard_routing(&self, routing: KeyboardRouting) -> Result<()> {
        self.post_webview_op("set_keyboard_routing", move |native| {
            set_keyboard_routing_for_wry_webview(&native.view, routing)
        })
    }
}

impl WebViewDispatch {
    /// Posts JavaScript evaluation to the WebView's run loop.
    pub fn post_eval_script(&self, script: impl Into<String>) -> Result<()> {
        let script = script.into();
        self.post_webview_op("evaluate_script", move |native| {
            native.view.evaluate_script(&script)
        })
    }

    /// Posts a bounds update to the WebView's run loop.
    pub fn post_set_bounds(&self, bounds: Rect) -> Result<()> {
        self.post_webview_op("set_bounds", move |native| native.view.set_bounds(bounds))
    }

    /// Posts a visibility update to the WebView's run loop.
    pub fn post_set_visible(&self, visible: bool) -> Result<()> {
        self.post_webview_op("set_visible", move |native| {
            native.view.set_visible(visible)
        })
    }

    /// Posts a request to move focus back to the parent window.
    ///
    /// On Windows this also lets the WebView receive vertical and horizontal
    /// wheel input over its content while the parent has keyboard focus, even
    /// when scrolling inactive windows is disabled.
    pub fn post_focus_parent(&self) -> Result<()> {
        self.post_webview_op("focus_parent", |native| {
            #[cfg(windows)]
            native.parent_wheel.get_or_init(|| {
                use wry::WebViewExtWindows;
                // Cache failure too. A parent on another UI thread cannot be
                // subclassed, and retrying on every focus return won't fix it.
                parent_wheel::ParentWheel::install(native.view.hwnd().0)
                    .inspect_err(|reason| {
                        log::warn!("Could not forward parent wheel input: {reason}")
                    })
                    .ok()
            });
            native.view.focus_parent()
        })
    }

    pub(crate) fn is_alive(&self) -> bool {
        // This is a gate for stale commands, not a lifetime reservation; posted work must still
        // tolerate the owner disappearing before the run loop executes it.
        self.inner.strong_count() > 0
    }

    pub(crate) fn post_eval_script_or_else<C>(
        &self,
        script: impl Into<String>,
        on_webview_closed: C,
    ) -> Result<()>
    where
        C: FnOnce() + Send + 'static,
    {
        let script = script.into();
        self.post_webview_op_or_else(
            "evaluate_script",
            move |native| native.view.evaluate_script(&script),
            on_webview_closed,
        )
    }

    fn post_webview_op<F>(&self, operation: &'static str, op: F) -> Result<()>
    where
        F: FnOnce(&NativeWebView) -> std::result::Result<(), wry::Error> + Send + 'static,
    {
        self.post_webview_op_or_else(operation, op, || {})
    }

    fn post_webview_op_or_else<F, C>(
        &self,
        operation: &'static str,
        op: F,
        on_webview_closed: C,
    ) -> Result<()>
    where
        F: FnOnce(&NativeWebView) -> std::result::Result<(), wry::Error> + Send + 'static,
        C: FnOnce() + Send + 'static,
    {
        if !self.is_alive() {
            // Run cleanup synchronously when the owner is already gone, so callers do not leave
            // side data behind for a post that will never be queued.
            on_webview_closed();
            return Err(Error::WebViewClosed);
        }

        let inner = self.inner.clone();
        let run = move || {
            let mut cleanup = AbandonedPostCleanup::new(on_webview_closed);
            let Some(webview) = inner.upgrade() else {
                // The owner can be dropped after a cross-thread post was accepted but before the
                // run loop executes it. Let callers clean up side data for that abandoned post.
                cleanup.run();
                return;
            };
            if let Err(error) = op(&webview) {
                log::error!("wxp WebView {operation} failed: {error}");
            }
            cleanup.disarm();
        };

        if RunLoop::is_run_loop_thread() {
            // Running inline preserves same-thread WebView error reporting and avoids queueing work
            // behind the command currently servicing the WebView.
            run();
        } else {
            RunLoop::post(move |_| run()).map_err(|_| Error::RunLoopNotInitialized)?;
        }

        Ok(())
    }
}
