use std::{cell::Cell, rc::Rc};

use wry::PageLoadEvent;
#[cfg(any(windows, test))]
use wry::WebView2CreationStage;

/// How far the current page has loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageLoadState {
    /// No content has started loading. Native WebView creation may still be running, because some
    /// backends continue it asynchronously after the builder has returned, or it may have failed.
    /// A navigation that fails before committing also leaves this state unchanged on macOS.
    NotStarted,
    Started,
    /// Navigation has ended. Windows and Linux report this for failed navigations too, while macOS
    /// reports it only on success, so a failed navigation stays in the previous state there.
    Finished,
}

#[cfg(any(windows, test))]
type FailureHandler = Box<dyn FnOnce(WebView2CreationStage, Option<i32>)>;

// A controller request can fail before the caller receives the monitor.
// Keep the first failure so registration order cannot hide it.
#[cfg(any(windows, test))]
#[derive(Default)]
struct Creation {
    failure: std::cell::OnceCell<(WebView2CreationStage, Option<i32>)>,
    handler: Cell<Option<FailureHandler>>,
}

/// Handle for reading [`PageLoadState`] on the thread that owns the WebView.
///
/// It can outlive the WebView, so a watchdog can hold it without extending the WebView's lifetime.
#[derive(Clone)]
pub struct PageLoadMonitor {
    state: Rc<Cell<PageLoadState>>,
    #[cfg(any(windows, test))]
    creation: Rc<Creation>,
}

impl PageLoadMonitor {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(any(windows, test))]
            creation: Rc::default(),
            state: Rc::new(Cell::new(PageLoadState::NotStarted)),
        }
    }

    /// Returns the latest page load state.
    pub fn state(&self) -> PageLoadState {
        self.state.get()
    }

    /// Registers one observer on the owning thread, replacing any pending observer.
    /// Each observer runs at most once, with a [WebView2CreationStage] and the
    /// HRESULT when available. Registration after a failure immediately replays
    /// the first failure, even through a clone of this monitor.
    #[cfg(any(windows, test))]
    pub fn on_creation_error(
        &self,
        handler: impl FnOnce(WebView2CreationStage, Option<i32>) + 'static,
    ) {
        if let Some(&(stage, hresult)) = self.creation.failure.get() {
            handler(stage, hresult);
        } else {
            self.creation.handler.set(Some(Box::new(handler)));
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn creation_failed(&self, stage: WebView2CreationStage, hresult: Option<i32>) {
        if self.creation.failure.set((stage, hresult)).is_err() {
            return;
        }
        if let Some(handler) = self.creation.handler.take() {
            handler(stage, hresult);
        }
    }

    pub(crate) fn record(&self, event: PageLoadEvent) {
        let state = match event {
            PageLoadEvent::Started => PageLoadState::Started,
            PageLoadEvent::Finished => PageLoadState::Finished,
        };
        log::info!("WebView page load state: {state:?}");
        self.state.set(state);
    }
}

#[test]
fn creation_failure_reaches_the_observer_in_either_order() {
    for early in [true, false] {
        let monitor = PageLoadMonitor::new();
        let observed = Rc::new(Cell::new(None));
        let fail = || monitor.creation_failed(WebView2CreationStage::Controller, Some(-2147024891));
        if early {
            fail();
            monitor.creation_failed(WebView2CreationStage::Initialization, None);
        }
        let result = observed.clone();
        monitor
            .clone()
            .on_creation_error(move |stage, hr| result.set(Some((stage, hr))));
        if !early {
            fail();
        }
        assert_eq!(
            observed.get(),
            Some((WebView2CreationStage::Controller, Some(-2147024891)))
        );
    }
}
