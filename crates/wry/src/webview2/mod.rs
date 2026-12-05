// Copyright 2020-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

mod drag_drop;
mod keyboard_routing;
mod util;

use std::{
  borrow::Cow,
  cell::RefCell,
  collections::{HashSet, VecDeque},
  fmt::Write,
  fs,
  path::PathBuf,
  rc::Rc,
  sync::mpsc,
};

use dpi::{PhysicalPosition, PhysicalSize};
use http::{Request, Response as HttpResponse, StatusCode};
use once_cell::sync::{Lazy, OnceCell};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
  core::{s, Interface, BOOL, HSTRING, PCWSTR, PWSTR},
  Win32::{
    Foundation::*,
    Globalization::*,
    Graphics::Gdi::*,
    System::{Com::*, LibraryLoader::GetModuleHandleW},
    UI::{Input::KeyboardAndMouse::SetFocus, Shell::*, WindowsAndMessaging::*},
  },
  UI::ViewManagement::UISettings,
};

use self::drag_drop::DragDropController;
use super::Theme;
use crate::{
  custom_protocol_workaround, proxy::ProxyConfig, Error, MemoryUsageLevel, NewWindowFeatures,
  NewWindowOpener, NewWindowResponse, PageLoadEvent, Rect, RequestAsyncResponder, Result,
  WebViewAttributes, RGBA,
};

type EventRegistrationToken = i64;

const PARENT_SUBCLASS_ID: u32 = WM_USER + 0x64;
const PARENT_DESTROY_MESSAGE: u32 = WM_USER + 0x65;
const MAIN_THREAD_DISPATCHER_SUBCLASS_ID: u32 = WM_USER + 0x66;
static EXEC_MSG_ID: Lazy<u32> = Lazy::new(|| unsafe { RegisterWindowMessageA(s!("Wry::ExecMsg")) });
static WINDOW_CLASS_NAME: OnceCell<HSTRING> = OnceCell::new();

// Design note for the wxp fork of this backend:
//
// Upstream wry creates the WebView2 environment/controller synchronously by
// running a nested message pump (`wait_with_pump`) until the async callback
// fires. Inside plug-in hosts (e.g. Ableton Live) that nested pump dispatches
// host editor-lifecycle callbacks re-entrantly and crashes. So this fork never
// pumps: `InnerWebView::new` returns immediately, creation continues from
// WebView2's own completion callbacks, and `WebViewState` holds the not-yet-
// ready handles. Consequences that ripple through this file: the public
// `controller()/environment()/webview()` return `Option`, and operations
// issued before creation finishes are buffered (`pending_bounds`,
// `pending_navigation`) and replayed in `finish_create_controller` once the
// initialization script has registered: WebView2 does not guarantee a script
// is ready to run until its completion handler has finished.
thread_local! {
  // Creations are also serialized one-at-a-time per thread: starting several at
  // once confuses WebView2's temporary native child-window association. Each
  // creation continues the next from its completion callback.
  static WEBVIEW2_CONTROLLER_CREATION_QUEUE: RefCell<WebView2ControllerCreationQueue> =
    RefCell::new(WebView2ControllerCreationQueue::default());
}

impl From<webview2_com::Error> for Error {
  fn from(err: webview2_com::Error) -> Self {
    Error::WebView2Error(err)
  }
}

impl From<windows::core::Error> for Error {
  fn from(err: windows::core::Error) -> Self {
    Error::WebView2Error(webview2_com::Error::WindowsError(err))
  }
}

pub(crate) struct InnerWebView {
  id: String,
  parent: RefCell<HWND>,
  hwnd: HWND,
  is_child: bool,
  state: Rc<RefCell<WebViewState>>,
}

#[derive(Default)]
struct WebView2ControllerCreationQueue {
  active: bool,
  pending: VecDeque<Box<dyn FnOnce()>>,
}

// Shared between `InnerWebView` and the in-flight creation callbacks (see the
// design note above). It bridges the gap between "construction returned" and
// "WebView2 is actually ready".
struct WebViewState {
  // False once `InnerWebView` is dropped. Creation callbacks check this so a
  // controller that finishes *after* the owner is gone is closed instead of
  // wired up (the owner can be dropped mid-creation in a plug-in host).
  alive: bool,
  // Desired visibility, remembered so a `set_visible` issued before the
  // controller exists is applied once it does.
  visible: bool,
  // The system text scale currently compensated for in the controller's zoom factor.
  text_scale: f64,
  controller: Option<ICoreWebView2Controller>,
  webview: Option<ICoreWebView2>,
  env: Option<ICoreWebView2Environment>,
  // Operations requested before creation finished; replayed by
  // `finish_create_controller`. Only the latest of each matters.
  pending_bounds: Option<(PhysicalSize<i32>, PhysicalPosition<i32>)>,
  pending_navigation: Option<PendingNavigation>,
  // Store FileDropController in here to make sure it gets dropped when
  // the webview gets dropped, otherwise we'll have a memory leak
  #[allow(dead_code)]
  drag_drop_controller: Option<DragDropController>,
  keyboard_event_routing: Rc<RefCell<crate::KeyboardEventRouting<u32>>>,
  keyboard_routing_installed: bool,
}

enum PendingNavigation {
  Url(String),
  UrlWithHeaders(String, http::HeaderMap),
  Html(String),
}

struct PendingWebViewCreation {
  // Keeping creation inputs together makes the WebView2 callback continuation explicit. It also
  // avoids borrowing stack-owned attributes across the asynchronous boundary.
  parent: HWND,
  hwnd: HWND,
  webview_id: String,
  data_directory: Option<HSTRING>,
  attributes: WebViewAttributes<'static>,
  pl_attrs: super::PlatformSpecificWebViewAttributes,
  is_child: bool,
  drop_handler: Option<Box<dyn Fn(crate::DragDropEvent) -> bool>>,
  background_color: Option<(u8, u8, u8, u8)>,
  state: Rc<RefCell<WebViewState>>,
}

impl Drop for InnerWebView {
  fn drop(&mut self) {
    let controller = {
      let mut state = self.state.borrow_mut();
      state.alive = false;
      state.webview = None;
      state.env = None;
      state.drag_drop_controller = None;
      state.controller.take()
    };

    if let Some(controller) = controller {
      let _ = unsafe { controller.Close() };
    }

    if self.is_child {
      let _ = unsafe { DestroyWindow(self.hwnd) };
    } else {
      unsafe { Self::dettach_parent_subclass(*self.parent.borrow()) }
    }
  }
}

impl InnerWebView {
  #[inline]
  pub fn new(
    window: &impl HasWindowHandle,
    attributes: WebViewAttributes,
    pl_attrs: super::PlatformSpecificWebViewAttributes,
  ) -> Result<Self> {
    let window = match window.window_handle()?.as_raw() {
      RawWindowHandle::Win32(window) => HWND(window.hwnd.get() as _),
      _ => return Err(Error::UnsupportedWindowHandle),
    };
    Self::new_in_hwnd(window, attributes, pl_attrs, false)
  }

  #[inline]
  pub fn new_as_child(
    parent: &impl HasWindowHandle,
    attributes: WebViewAttributes,
    pl_attrs: super::PlatformSpecificWebViewAttributes,
  ) -> Result<Self> {
    let parent = match parent.window_handle()?.as_raw() {
      RawWindowHandle::Win32(parent) => HWND(parent.hwnd.get() as _),
      _ => return Err(Error::UnsupportedWindowHandle),
    };

    Self::new_in_hwnd(parent, attributes, pl_attrs, true)
  }

  #[inline]
  fn new_in_hwnd(
    parent: HWND,
    mut attributes: WebViewAttributes,
    pl_attrs: super::PlatformSpecificWebViewAttributes,
    is_child: bool,
  ) -> Result<Self> {
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

    let hwnd = Self::create_container_hwnd(parent, &attributes, is_child)?;

    let drop_handler = attributes.drag_drop_handler.take();
    let bounds = attributes.bounds;

    let id = attributes
      .id
      .map(|id| id.to_string())
      .unwrap_or_else(|| (hwnd.0 as isize).to_string());

    let background_color = if attributes.transparent {
      Some((0, 0, 0, 0))
    } else {
      attributes.background_color
    };

    let data_directory = attributes
      .context
      .as_deref()
      .and_then(|context| context.data_directory())
      .map(HSTRING::from);
    let attributes = Self::detach_attribute_lifetime(attributes);

    let visible = attributes.visible;
    let state = Rc::new(RefCell::new(WebViewState {
      alive: true,
      visible,
      text_scale: 1.0,
      controller: None,
      webview: None,
      env: None,
      pending_bounds: None,
      pending_navigation: None,
      drag_drop_controller: None,
      keyboard_event_routing: Default::default(),
      keyboard_routing_installed: false,
    }));

    Self::begin_create_environment(PendingWebViewCreation {
      parent,
      hwnd,
      webview_id: id.clone(),
      data_directory,
      attributes,
      pl_attrs,
      is_child,
      drop_handler,
      background_color,
      state: state.clone(),
    })?;

    let w = Self {
      id,
      parent: RefCell::new(parent),
      hwnd,
      is_child,
      state,
    };

    if is_child {
      w.set_bounds(bounds.unwrap_or_default())?;
    } else {
      w.resize_to_parent()?;
    }

    Ok(w)
  }

  #[inline]
  fn create_container_hwnd(
    parent: HWND,
    attributes: &WebViewAttributes,
    is_child: bool,
  ) -> Result<HWND> {
    unsafe extern "system" fn default_window_proc(
      hwnd: HWND,
      msg: u32,
      wparam: WPARAM,
      lparam: LPARAM,
    ) -> LRESULT {
      if msg == WM_SETFOCUS {
        // Fix https://github.com/DioxusLabs/dioxus/issues/2900
        // Get the first child window of the window
        let child = GetWindow(hwnd, GW_CHILD).ok();
        if child.is_some() {
          // Set focus to the child window(WebView document)
          let _ = SetFocus(child);
        }
      }

      DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    let class_name = WINDOW_CLASS_NAME.get_or_init(|| {
      // WNDCLASS names are process-global. Multiple VST3/AU wrapper DLLs can load their own copy
      // of wry into one DAW process, so a fixed "WRY_WEBVIEW" class can bind a window to another
      // module's window procedure. Use this module's static address as a stable per-image suffix.
      let unique_id = std::ptr::addr_of!(WINDOW_CLASS_NAME) as usize;
      HSTRING::from(format!("WRY_WEBVIEW_{unique_id:x}"))
    });

    let class = WNDCLASSEXW {
      cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
      style: CS_HREDRAW | CS_VREDRAW,
      lpfnWndProc: Some(default_window_proc),
      cbClsExtra: 0,
      cbWndExtra: 0,
      hInstance: unsafe { HINSTANCE(GetModuleHandleW(PCWSTR::null()).unwrap_or_default().0) },
      hIcon: HICON::default(),
      hCursor: HCURSOR::default(),
      hbrBackground: HBRUSH::default(),
      lpszMenuName: PCWSTR::null(),
      lpszClassName: PCWSTR(class_name.as_ptr()),
      hIconSm: HICON::default(),
    };

    unsafe { RegisterClassExW(&class) };

    let mut window_styles = WS_CHILD | WS_CLIPCHILDREN;
    if attributes.visible {
      window_styles |= WS_VISIBLE;
    }

    let dpi = unsafe { util::hwnd_dpi(parent) };
    let scale_factor = util::dpi_to_scale_factor(dpi);

    // Creation can run from a deferred task outside the host's DPI scope. The coordinates below
    // are in the parent's coordinate space, so create the container in the parent's context.
    let _dpi_context = util::WindowDpiContextGuard::enter(parent);
    let (x, y, width, height) = if is_child {
      let (x, y) = attributes
        .bounds
        .map(|b| b.position.to_physical::<f64>(scale_factor))
        .map(Into::into)
        .unwrap_or((CW_USEDEFAULT, CW_USEDEFAULT));
      let (width, height) = attributes
        .bounds
        .map(|b| b.size.to_physical::<u32>(scale_factor))
        .map(Into::into)
        .unwrap_or((CW_USEDEFAULT, CW_USEDEFAULT));

      (x, y, width, height)
    } else {
      let PhysicalSize { width, height } = Self::parent_bounds(parent)?;
      (0, 0, width, height)
    };

    let hwnd = unsafe {
      CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        PCWSTR(class_name.as_ptr()),
        PCWSTR::null(),
        window_styles,
        x,
        y,
        width,
        height,
        Some(parent),
        None,
        GetModuleHandleW(PCWSTR::null()).map(Into::into).ok(),
        None,
      )?
    };

    unsafe {
      SetWindowPos(
        hwnd,
        Some(HWND_TOP),
        0,
        0,
        0,
        0,
        SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOOWNERZORDER | SWP_NOSIZE,
      )
    }?;

    Ok(hwnd)
  }

  /// Erases the caller's borrow from `WebViewAttributes` so it can be moved into
  /// the deferred creation callbacks (which outlive this call).
  ///
  /// SAFETY: `id` and `context` are the only borrowed fields. They are copied
  /// out beforehand and cleared to `None` here, so after this no field actually
  /// references caller-owned data and the `'static` transmute is sound. If a
  /// future borrowed field is added to `WebViewAttributes`, it MUST be handled
  /// here too or this becomes unsound.
  fn detach_attribute_lifetime(
    mut attributes: WebViewAttributes<'_>,
  ) -> WebViewAttributes<'static> {
    attributes.id = None;
    attributes.context = None;
    unsafe { std::mem::transmute::<WebViewAttributes<'_>, WebViewAttributes<'static>>(attributes) }
  }

  #[inline]
  fn begin_create_environment(mut creation: PendingWebViewCreation) -> Result<()> {
    if let Some(env) = creation.pl_attrs.environment.take() {
      Self::begin_create_controller(env, creation);
      return Ok(());
    }

    // Do not wait here with `webview2_com::wait_with_pump`. In Ableton Live, rapidly toggling an
    // embedded plug-in editor can crash when a nested pump dispatches host GUI lifecycle callbacks
    // while `set_parent`/`show` is still on the stack. Continue from WebView2's callback instead.
    let data_directory = creation.data_directory.take();

    // additional browser args
    let additional_browser_args = creation
      .pl_attrs
      .additional_browser_args
      .take()
      .unwrap_or_else(|| {
        // remove "mini menu" - See https://github.com/tauri-apps/wry/issues/535
        // and "smart screen" - See https://github.com/tauri-apps/tauri/issues/1345
        let default_args = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection";
        let mut arguments = String::from(default_args);

        if creation.attributes.autoplay {
          arguments.push_str(" --autoplay-policy=no-user-gesture-required");
        }

        if let Some(proxy_setting) = &creation.attributes.proxy_config {
          match proxy_setting {
            ProxyConfig::Http(endpoint) => {
              arguments.push_str(" --proxy-server=http://");
              arguments.push_str(&endpoint.host);
              arguments.push(':');
              arguments.push_str(&endpoint.port);
            }
            ProxyConfig::Socks5(endpoint) => {
              arguments.push_str(" --proxy-server=socks5://");
              arguments.push_str(&endpoint.host);
              arguments.push(':');
              arguments.push_str(&endpoint.port);
            }
          };
        }

        arguments
      });

    let options = CoreWebView2EnvironmentOptions::default();
    unsafe {
      options.set_additional_browser_arguments(additional_browser_args);
      options.set_are_browser_extensions_enabled(creation.pl_attrs.browser_extensions_enabled);

      // Get user's system language
      let lcid = GetUserDefaultUILanguage();
      let mut lang = [0; MAX_LOCALE_NAME as usize];
      LCIDToLocaleName(lcid as u32, Some(&mut lang), LOCALE_ALLOW_NEUTRAL_NAMES);
      options.set_language(String::from_utf16_lossy(&lang));

      let scroll_bar_style = match creation.pl_attrs.scroll_bar_style {
        ScrollBarStyle::Default => COREWEBVIEW2_SCROLLBAR_STYLE_DEFAULT,
        ScrollBarStyle::FluentOverlay => COREWEBVIEW2_SCROLLBAR_STYLE_FLUENT_OVERLAY,
      };

      options.set_scroll_bar_style(scroll_bar_style);

      CreateCoreWebView2EnvironmentWithOptions(
        PCWSTR::null(),
        &data_directory.unwrap_or_default(),
        &ICoreWebView2EnvironmentOptions::from(options),
        &CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
          move |error_code, environment| {
            if let Err(error) = error_code {
              Self::log_async_creation_error("environment", &error);
              return Ok(());
            }

            let Some(environment) = environment else {
              Self::log_async_creation_error("environment", &windows::core::Error::from(E_POINTER));
              return Ok(());
            };

            log::info!("WebView2 environment created");
            Self::begin_create_controller(environment, creation);
            Ok(())
          },
        )),
      )?;
    }

    Ok(())
  }

  #[inline]
  fn begin_create_controller(env: ICoreWebView2Environment, creation: PendingWebViewCreation) {
    // Starting several WebView2 controller creations at once can also confuse temporary native
    // child-window association. Serializing them preserves the old one-at-a-time behavior without
    // pumping unrelated host messages.
    Self::enqueue_controller_creation(Box::new(move || {
      if !creation.state.borrow().alive {
        Self::complete_controller_creation();
        return;
      }

      let hwnd = creation.hwnd;
      let incognito = creation.attributes.incognito;
      let background_color = creation.background_color;
      let env_for_callback = env.clone();
      let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |error_code, controller| {
          Self::complete_controller_creation();

          if let Err(error) = error_code {
            Self::log_async_creation_error("controller", &error);
            return Ok(());
          }

          let Some(controller) = controller else {
            Self::log_async_creation_error("controller", &windows::core::Error::from(E_POINTER));
            return Ok(());
          };

          log::info!("WebView2 controller created");
          Self::finish_create_controller(env_for_callback.clone(), controller, creation);
          Ok(())
        },
      ));

      let result = unsafe {
        if let Ok(env10) = env.cast::<ICoreWebView2Environment10>() {
          match env10.CreateCoreWebView2ControllerOptions() {
            Ok(controller_opts) => {
              if let Some((r, g, b, mut a)) = background_color {
                if let Ok(opts3) = controller_opts.cast::<ICoreWebView2ControllerOptions3>() {
                  if a != 0 {
                    a = 255;
                  }
                  if let Err(error) = opts3.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                    R: r,
                    G: g,
                    B: b,
                    A: a,
                  }) {
                    Self::complete_controller_creation();
                    return Self::log_async_creation_error("controller options", &error);
                  }
                }
              }

              if let Err(error) = controller_opts.SetIsInPrivateModeEnabled(incognito) {
                Self::complete_controller_creation();
                return Self::log_async_creation_error("controller options", &error);
              }

              env10.CreateCoreWebView2ControllerWithOptions(hwnd, &controller_opts, &handler)
            }
            Err(error) => Err(error),
          }
        } else {
          env.CreateCoreWebView2Controller(hwnd, &handler)
        }
      };

      if let Err(error) = result {
        Self::complete_controller_creation();
        Self::log_async_creation_error("controller", &error);
      }
    }));
  }

  fn enqueue_controller_creation(task: Box<dyn FnOnce()>) {
    let task = WEBVIEW2_CONTROLLER_CREATION_QUEUE.with(|queue| {
      let mut queue = queue.borrow_mut();
      if queue.active {
        queue.pending.push_back(task);
        None
      } else {
        queue.active = true;
        Some(task)
      }
    });

    if let Some(task) = task {
      task();
    }
  }

  fn complete_controller_creation() {
    let task = WEBVIEW2_CONTROLLER_CREATION_QUEUE.with(|queue| {
      let mut queue = queue.borrow_mut();
      if let Some(task) = queue.pending.pop_front() {
        Some(task)
      } else {
        queue.active = false;
        None
      }
    });

    if let Some(task) = task {
      task();
    }
  }

  // Uses `log` unconditionally: these failures happen in callbacks with no caller to return an
  // error to, so they must stay visible in release builds.
  fn log_async_creation_error(context: &str, error: &windows::core::Error) {
    log::error!("WebView2 async {context} creation failed: {error:?}");
  }

  fn finish_create_controller(
    env: ICoreWebView2Environment,
    controller: ICoreWebView2Controller,
    mut creation: PendingWebViewCreation,
  ) {
    if !creation.state.borrow().alive {
      let _ = unsafe { controller.Close() };
      return;
    }

    creation.attributes.visible = creation.state.borrow().visible;
    if let Err(error) = Self::install_text_scale_compensation(&controller, &creation.state) {
      log::warn!("Could not compensate for Windows text scaling in WebView2: {error:?}");
    }

    // One registration gives one completion to continue from. The separator keeps a script ending
    // in a line comment or without a semicolon from swallowing the next one.
    let init_script = std::iter::once(String::from(
      r#"Object.defineProperty(window, 'ipc', { value: Object.freeze({ postMessage: s=> window.chrome.webview.postMessage(s) }) });"#,
    ))
    .chain(
      std::mem::take(&mut creation.attributes.initialization_scripts)
        .into_iter()
        .map(|init_script| init_script.script),
    )
    .collect::<Vec<_>>()
    .join("\n;\n");

    let (webview, initial_navigation) = match Self::init_webview(
      creation.parent,
      creation.hwnd,
      creation.webview_id,
      creation.attributes,
      &env,
      &controller,
      creation.pl_attrs,
      creation.is_child,
    ) {
      Ok(initialized) => initialized,
      Err(error) => {
        log::error!("WebView2 initialization failed after controller creation: {error:?}");
        let _ = unsafe { controller.Close() };
        return;
      }
    };

    // The handles stay unpublished until registration finishes, so a navigation requested in the
    // meantime is buffered in `pending_navigation` like any other pre-creation request.
    let script_webview = webview.clone();
    let failure_controller = controller.clone();
    let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
      move |error_code, _| {
        // Registration leaves a window in which the owner can be dropped and `hwnd` destroyed.
        if !creation.state.borrow().alive {
          let _ = unsafe { controller.Close() };
          return Ok(());
        }

        if let Err(error) = error_code {
          // A page without the IPC bridge cannot talk to the host.
          log::error!("WebView2 initialization script registration failed: {error:?}");
          let _ = unsafe { controller.Close() };
          return Ok(());
        }
        log::info!("WebView2 initialization script registered");

        let drag_drop_controller = creation.drop_handler.map(|handler| {
          // Disable file drops, so our handler can capture it
          unsafe {
            let _ = controller
              .cast::<ICoreWebView2Controller4>()
              .and_then(|c| c.SetAllowExternalDrop(false));
          }
          DragDropController::new(creation.hwnd, handler)
        });

        let (pending_bounds, pending_navigation, visible) = {
          let mut state = creation.state.borrow_mut();
          state.env = Some(env.clone());
          state.controller = Some(controller.clone());
          state.webview = Some(webview.clone());
          state.drag_drop_controller = drag_drop_controller;
          (
            state.pending_bounds.take(),
            state.pending_navigation.take(),
            state.visible,
          )
        };

        unsafe {
          let _ = ShowWindow(
            creation.hwnd,
            match visible {
              true => SW_SHOW,
              false => SW_HIDE,
            },
          );
          let _ = controller.SetIsVisible(visible);
        }

        if let Some((size, position)) = pending_bounds {
          let _ = Self::apply_bounds(creation.hwnd, &controller, size, position);
        }

        // A request made while creation was in flight is newer than the URL given at construction.
        if let Some(navigation) = pending_navigation.or(initial_navigation) {
          if let Err(error) = Self::apply_navigation(&env, &webview, navigation) {
            log::error!("WebView2 navigation failed: {error:?}");
          }
        }

        let keyboard_event_routing = creation.state.borrow().keyboard_event_routing.clone();
        unsafe {
          keyboard_routing::install(creation.parent, creation.hwnd, keyboard_event_routing);
        }
        creation.state.borrow_mut().keyboard_routing_installed = true;
        Ok(())
      },
    ));

    let result = unsafe {
      script_webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(init_script), &handler)
    };
    if let Err(error) = result {
      log::error!("WebView2 initialization script registration failed: {error:?}");
      let _ = unsafe { failure_controller.Close() };
    }
  }

  fn apply_bounds(
    hwnd: HWND,
    controller: &ICoreWebView2Controller,
    size: PhysicalSize<i32>,
    position: PhysicalPosition<i32>,
  ) -> Result<()> {
    // The controller completion callback can run outside the host's DPI scope; see
    // `WindowDpiContextGuard`.
    let _dpi_context = util::WindowDpiContextGuard::enter(hwnd);
    unsafe {
      controller.SetBounds(RECT {
        top: 0,
        left: 0,
        right: size.width,
        bottom: size.height,
      })?;

      SetWindowPos(
        hwnd,
        None,
        position.x,
        position.y,
        size.width,
        size.height,
        SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOZORDER,
      )?;
    }

    Ok(())
  }

  fn update_text_scale_compensation(
    controller: &ICoreWebView2Controller,
    settings: &UISettings,
    state: &RefCell<WebViewState>,
  ) -> windows::core::Result<()> {
    let text_scale = settings.TextScaleFactor()?;
    let previous = state.borrow().text_scale;
    if previous == text_scale {
      return Ok(());
    }
    // Preserve the existing page zoom. Monitor moves also raise the rasterization event, but
    // the compensation depends only on the system text size.
    let mut zoom = 1.0;
    unsafe {
      controller.ZoomFactor(&mut zoom)?;
      controller.SetZoomFactor(zoom * previous / text_scale)?;
    }
    state.borrow_mut().text_scale = text_scale;
    Ok(())
  }

  fn install_text_scale_compensation(
    controller: &ICoreWebView2Controller,
    state: &Rc<RefCell<WebViewState>>,
  ) -> Result<()> {
    let controller3 = match controller.cast::<ICoreWebView2Controller3>() {
      Ok(controller) => controller,
      // Older runtimes cannot report changes to the rasterization scale.
      Err(error) if error.code() == E_NOINTERFACE => return Ok(()),
      Err(error) => return Err(error.into()),
    };
    let settings = UISettings::new()?;
    let event_settings = settings.clone();
    let state_ref = Rc::downgrade(state);
    // WebView2 includes text scaling in the rasterization scale. Compensating with page zoom
    // keeps fixed-size editors inside their native bounds and preserves per-monitor DPI tracking.
    unsafe {
      controller3.add_RasterizationScaleChanged(
        &RasterizationScaleChangedEventHandler::create(Box::new(move |controller, _| {
          if let (Some(controller), Some(state)) = (controller, state_ref.upgrade()) {
            Self::update_text_scale_compensation(&controller, &event_settings, &state)?;
          }
          Ok(())
        })),
        &mut EventRegistrationToken::default(),
      )?;
    }
    Self::update_text_scale_compensation(controller, &settings, state)?;
    Ok(())
  }

  fn apply_navigation(
    env: &ICoreWebView2Environment,
    webview: &ICoreWebView2,
    navigation: PendingNavigation,
  ) -> Result<()> {
    match navigation {
      PendingNavigation::Url(url) => {
        let url = HSTRING::from(url);
        unsafe { webview.Navigate(&url) }.map_err(Into::into)
      }
      PendingNavigation::UrlWithHeaders(url, headers) => {
        load_url_with_headers(webview, env, &url, headers)
      }
      PendingNavigation::Html(html) => {
        let html = HSTRING::from(html);
        unsafe { webview.NavigateToString(&html) }.map_err(Into::into)
      }
    }
  }

  #[allow(clippy::too_many_arguments)]
  #[inline]
  fn init_webview(
    parent: HWND,
    hwnd: HWND,
    webview_id: String,
    mut attributes: WebViewAttributes,
    env: &ICoreWebView2Environment,
    controller: &ICoreWebView2Controller,
    pl_attrs: super::PlatformSpecificWebViewAttributes,
    is_child: bool,
  ) -> Result<(ICoreWebView2, Option<PendingNavigation>)> {
    let webview = unsafe { controller.CoreWebView2()? };

    // Theme
    if let Some(theme) = pl_attrs.theme {
      if let Err(error) = unsafe { set_theme(&webview, theme) } {
        match error {
          // Ignore cast error
          Error::WebView2Error(webview2_com::Error::WindowsError(windows_error))
            if windows_error.code() == E_NOINTERFACE => {}
          // Return error if other things went wrong
          _ => return Err(error),
        };
      }
    }

    // Background color
    if let Some(background_color) = attributes.background_color {
      if !attributes.transparent {
        unsafe { set_background_color(controller, background_color)? };
      }
    }

    // Transparent
    if attributes.transparent && !is_windows_7() {
      unsafe { set_background_color(controller, (0, 0, 0, 0))? };
    }

    // The EventRegistrationToken is an out-param from all of the event registration calls. We're
    // taking it in the local variable and then just ignoring it because all of the event handlers
    // are registered for the life of the webview, but if we wanted to be able to remove them later
    // we would hold onto them in self.
    let mut token = EventRegistrationToken::default();

    // Webview Settings
    unsafe { Self::set_webview_settings(&webview, &attributes, &pl_attrs)? };

    // Webview handlers
    unsafe { Self::attach_handlers(hwnd, &webview, &mut attributes, &mut token, env)? };

    // IPC handler
    unsafe { Self::attach_ipc_handler(&webview, &mut attributes, &mut token)? };

    // Custom protocols handler
    let http_or_https = if pl_attrs.use_https { "https" } else { "http" };
    let custom_protocols: HashSet<String> = attributes
      .custom_protocols
      .iter()
      .map(|n| n.0.clone())
      .collect();
    if !attributes.custom_protocols.is_empty() {
      unsafe {
        Self::attach_custom_protocol_handler(
          &webview,
          env,
          hwnd,
          webview_id,
          http_or_https,
          &mut attributes,
          &mut token,
        )?
      };
    }

    // Enable clipboard
    if attributes.clipboard {
      unsafe {
        webview.add_PermissionRequested(
          &PermissionRequestedEventHandler::create(Box::new(|_, args| {
            let Some(args) = args else { return Ok(()) };

            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
            args.PermissionKind(&mut kind)?;
            if kind == COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ {
              args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)?;
            }

            Ok(())
          })),
          &mut token,
        )?;
      }
    }

    // Navigation
    let initial_navigation = if let Some(mut url) = attributes.url {
      if let Some((protocol, _)) = url.split_once("://") {
        if custom_protocols.contains(protocol) {
          // WebView2 supports non-standard protocols only on Windows 10+, so we have to use this workaround
          // See https://github.com/MicrosoftEdge/WebView2Feedback/issues/73
          url = custom_protocol_workaround::apply_uri_work_around(&url, http_or_https, protocol)
        }
      }

      Some(match attributes.headers {
        Some(headers) => PendingNavigation::UrlWithHeaders(url, headers),
        None => PendingNavigation::Url(url),
      })
    } else {
      attributes.html.map(PendingNavigation::Html)
    };

    // Subclass parent for resizing and focus
    if !is_child {
      unsafe { Self::attach_parent_subclass(parent, controller) };
    }

    unsafe {
      controller.SetIsVisible(attributes.visible)?;

      if attributes.focused {
        if let Err(error) = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) {
          // Cubase VST3 child windows have returned E_INVALIDARG here even though WebView2
          // creation succeeded. Treating that focus failure as construction failure leaves the
          // plug-in window blank, while the only lost behavior is best-effort initial focus.
          if !is_child || error.code() != E_INVALIDARG {
            return Err(error.into());
          }
        }
      }
    }

    // Extension loading
    if pl_attrs.browser_extensions_enabled {
      if let Some(extension_path) = pl_attrs.extension_path {
        unsafe {
          Self::load_extensions(&webview, &extension_path)?;
        }
      }
    }

    Ok((webview, initial_navigation))
  }

  #[inline]
  unsafe fn set_webview_settings(
    webview: &ICoreWebView2,
    attributes: &WebViewAttributes,
    pl_attrs: &super::PlatformSpecificWebViewAttributes,
  ) -> Result<()> {
    let settings = webview.Settings()?;
    settings.SetIsStatusBarEnabled(false)?;
    settings.SetAreDefaultContextMenusEnabled(pl_attrs.default_context_menus)?;
    settings.SetIsZoomControlEnabled(attributes.zoom_hotkeys_enabled)?;
    settings.SetAreDevToolsEnabled(attributes.devtools)?;
    settings.SetIsScriptEnabled(!attributes.javascript_disabled)?;

    if let Some(user_agent) = &attributes.user_agent {
      if let Ok(settings2) = settings.cast::<ICoreWebView2Settings2>() {
        settings2.SetUserAgent(&HSTRING::from(user_agent))?;
      }
    }

    if !pl_attrs.browser_accelerator_keys {
      if let Ok(settings3) = settings.cast::<ICoreWebView2Settings3>() {
        settings3.SetAreBrowserAcceleratorKeysEnabled(false)?;
      }
    }

    if let Ok(settings4) = settings.cast::<ICoreWebView2Settings4>() {
      settings4.SetIsGeneralAutofillEnabled(attributes.general_autofill_enabled)?;
    }

    if let Ok(settings5) = settings.cast::<ICoreWebView2Settings5>() {
      settings5.SetIsPinchZoomEnabled(attributes.zoom_hotkeys_enabled)?;
    }

    if let Ok(settings6) = settings.cast::<ICoreWebView2Settings6>() {
      settings6.SetIsSwipeNavigationEnabled(attributes.back_forward_navigation_gestures)?;
    }

    if let Ok(settings9) = settings.cast::<ICoreWebView2Settings9>() {
      settings9.SetIsNonClientRegionSupportEnabled(true)?;
    }

    Ok(())
  }

  #[inline]
  unsafe fn attach_handlers(
    hwnd: HWND,
    webview: &ICoreWebView2,
    attributes: &mut WebViewAttributes,
    token: &mut EventRegistrationToken,
    env: &ICoreWebView2Environment,
  ) -> Result<()> {
    // Close container HWND when `window.close` is called in JS
    webview.add_WindowCloseRequested(
      &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| DestroyWindow(hwnd))),
      token,
    )?;

    // Document title changed handler
    if let Some(document_title_changed_handler) = attributes.document_title_changed_handler.take() {
      webview.add_DocumentTitleChanged(
        &DocumentTitleChangedEventHandler::create(Box::new(move |webview, _| {
          let Some(webview) = webview else {
            return Ok(());
          };

          let title = {
            let mut title = PWSTR::null();
            webview.DocumentTitle(&mut title)?;
            take_pwstr(title)
          };

          document_title_changed_handler(title);
          Ok(())
        })),
        token,
      )?;
    }

    // Page load handler
    if let Some(on_page_load_handler) = attributes.on_page_load_handler.take() {
      let on_page_load_handler = Rc::new(on_page_load_handler);
      let on_page_load_handler_ = on_page_load_handler.clone();

      webview.add_ContentLoading(
        &ContentLoadingEventHandler::create(Box::new(move |webview, _| {
          let Some(webview) = webview else {
            return Ok(());
          };

          on_page_load_handler_(PageLoadEvent::Started, Self::url_from_webview(&webview)?);

          Ok(())
        })),
        token,
      )?;
      webview.add_NavigationCompleted(
        &NavigationCompletedEventHandler::create(Box::new(move |webview, _| {
          let Some(webview) = webview else {
            return Ok(());
          };

          on_page_load_handler(PageLoadEvent::Finished, Self::url_from_webview(&webview)?);

          Ok(())
        })),
        token,
      )?;
    }

    // Navigation handler
    if let Some(nav_callback) = attributes.navigation_handler.take() {
      webview.add_NavigationStarting(
        &NavigationStartingEventHandler::create(Box::new(move |_, args| {
          let Some(args) = args else {
            return Ok(());
          };

          let uri = {
            let mut uri = PWSTR::null();
            args.Uri(&mut uri)?;
            take_pwstr(uri)
          };

          let allow = nav_callback(uri);
          args.SetCancel(!allow)?;

          Ok(())
        })),
        token,
      )?;
    }

    let new_window_req_handler = attributes
      .new_window_req_handler
      .take()
      .map(std::rc::Rc::new);
    let env_ = env.clone();
    // New window handler
    webview.add_NewWindowRequested(
      &NewWindowRequestedEventHandler::create(Box::new(move |webview, args| {
        let Some(args) = args else {
          return Ok(());
        };

        if let Some(new_window_req_handler) = &new_window_req_handler {
          let webview = webview.unwrap();
          let uri = {
            let mut uri = PWSTR::null();
            args.Uri(&mut uri)?;
            take_pwstr(uri)
          };

          let features = args
            .WindowFeatures()
            .map(|f| {
              let mut position = None;
              let mut size = None;

              let mut has_position: BOOL = false.into();
              let _ = f.HasPosition(&mut has_position);

              if has_position.as_bool() {
                let mut left = 0;
                let _ = f.Left(&mut left);
                let mut top = 0;
                let _ = f.Top(&mut top);
                position.replace(dpi::LogicalPosition::new(left as f64, top as f64));
              }

              let mut has_size: BOOL = false.into();
              let _ = f.HasSize(&mut has_size);
              if has_size.as_bool() {
                let mut width = 0;
                let _ = f.Width(&mut width);
                let mut height = 0;
                let _ = f.Height(&mut height);
                size.replace(dpi::LogicalSize::new(width as f64, height as f64));
              }

              NewWindowFeatures {
                position,
                size,
                opener: NewWindowOpener {
                  webview: webview.clone(),
                  environment: env_.clone(),
                },
              }
            })
            .unwrap_or_else(|_| NewWindowFeatures {
              position: None,
              size: None,
              opener: NewWindowOpener {
                webview: webview.clone(),
                environment: env_.clone(),
              },
            });

          let new_window_req_handler = new_window_req_handler.clone();
          let deferral = args.GetDeferral()?;
          // Use `dispatch_handler` to schedule the run on the message loop after this callback completes,
          // this is needed for `new_window_req_handler` to create new webviews for `NewWindowResponse::Create`
          // or it will deadlock, see https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/threading-model#reentrancy
          Self::dispatch_handler(hwnd, move || match new_window_req_handler(uri, features) {
            NewWindowResponse::Allow => {
              let _ = args.SetHandled(false);
              let _ = deferral.Complete();
            }
            NewWindowResponse::Create { webview } => {
              let _ = args.SetHandled(true);
              let _ = args.SetNewWindow(&webview);
              let _ = deferral.Complete();
            }
            NewWindowResponse::Deny => {
              let _ = args.SetHandled(true);
              let _ = deferral.Complete();
            }
          });
        } else {
          args.SetHandled(true)?;
        }

        Ok(())
      })),
      token,
    )?;
    Self::attach_main_thread_dispatcher(hwnd);

    // Download handler
    if attributes.download_started_handler.is_some()
      || attributes.download_completed_handler.is_some()
    {
      let mut download_started_handler = attributes.download_started_handler.take();
      let download_completed_handler = attributes.download_completed_handler.take();

      let webview4: ICoreWebView2_4 = webview.cast()?;
      webview4.add_DownloadStarting(
        &DownloadStartingEventHandler::create(Box::new(move |_, args| {
          let Some(args) = args else {
            return Ok(());
          };

          let uri = {
            let mut uri = PWSTR::null();
            args.DownloadOperation()?.Uri(&mut uri)?;
            take_pwstr(uri)
          };

          if let Some(download_completed_handler) = &download_completed_handler {
            let download_completed_handler = download_completed_handler.clone();

            args.DownloadOperation()?.add_StateChanged(
              &StateChangedEventHandler::create(Box::new(move |download_operation, _| {
                let Some(download_operation) = download_operation else {
                  return Ok(());
                };

                let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
                download_operation.State(&mut state)?;

                if state != COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS {
                  let uri = {
                    let mut uri = PWSTR::null();
                    download_operation.Uri(&mut uri)?;
                    take_pwstr(uri)
                  };

                  let success = state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED;

                  let path = if success {
                    let mut path = PWSTR::null();
                    download_operation.ResultFilePath(&mut path)?;
                    Some(PathBuf::from(take_pwstr(path)))
                  } else {
                    None
                  };

                  download_completed_handler(uri, path, success);
                }

                Ok(())
              })),
              &mut EventRegistrationToken::default(),
            )?;
          }

          if let Some(download_started_handler) = &mut download_started_handler {
            let mut path = {
              let mut path = PWSTR::null();
              args.ResultFilePath(&mut path)?;
              let path = take_pwstr(path);
              PathBuf::from(&path)
            };

            if download_started_handler(uri, &mut path) {
              let simplified = dunce::simplified(&path);
              let path = HSTRING::from(simplified);
              args.SetResultFilePath(&path)?;
              args.SetHandled(true)?;
            } else {
              args.SetCancel(true)?;
            }
          }

          Ok(())
        })),
        token,
      )?;
    }

    Ok(())
  }

  #[inline]
  unsafe fn attach_ipc_handler(
    webview: &ICoreWebView2,
    attributes: &mut WebViewAttributes,
    token: &mut EventRegistrationToken,
  ) -> Result<()> {
    let ipc_handler = attributes.ipc_handler.take();
    webview.add_WebMessageReceived(
      &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
        let (Some(args), Some(ipc_handler)) = (args, &ipc_handler) else {
          return Ok(());
        };

        let url = {
          let mut url = PWSTR::null();
          args.Source(&mut url)?;
          take_pwstr(url)
        };

        let js = {
          let mut js = PWSTR::null();
          args.TryGetWebMessageAsString(&mut js)?;
          take_pwstr(js)
        };

        #[cfg(feature = "tracing")]
        let _span = tracing::info_span!(parent: None, "wry::ipc::handle").entered();
        ipc_handler(Request::builder().uri(url).body(js).unwrap());

        Ok(())
      })),
      token,
    )?;

    Ok(())
  }

  #[inline]
  unsafe fn attach_custom_protocol_handler(
    webview: &ICoreWebView2,
    env: &ICoreWebView2Environment,
    hwnd: HWND,
    webview_id: String,
    http_or_https: &'static str,
    attributes: &mut WebViewAttributes,
    token: &mut EventRegistrationToken,
  ) -> Result<()> {
    for name in attributes.custom_protocols.keys() {
      // WebView2 supports non-standard protocols only on Windows 10+, so we have to use this workaround
      // See https://github.com/MicrosoftEdge/WebView2Feedback/issues/73
      let work_around_uri = custom_protocol_workaround::work_around_uri_prefix(http_or_https, name);
      let filter = HSTRING::from(format!("{work_around_uri}*"));

      // If WebView2 version is high enough, use the new API to add the filter to allow Shared Workers and
      // iframes to work with custom protocols
      // See https://github.com/MicrosoftEdge/WebView2Feedback/issues/1114
      if let Ok(webview_22) = webview.cast::<ICoreWebView2_22>() {
        webview_22.AddWebResourceRequestedFilterWithRequestSourceKinds(
          &filter,
          COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
          COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
        )?;
      } else {
        // Fallback to the old API
        webview.AddWebResourceRequestedFilter(&filter, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
      }
    }

    let env = env.clone();
    let custom_protocols = std::mem::take(&mut attributes.custom_protocols);
    let main_thread_id = std::thread::current().id();

    webview.add_WebResourceRequested(
      &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
          return Ok(());
        };

        #[cfg(feature = "tracing")]
        let span = tracing::info_span!(parent: None, "wry::custom_protocol::handle", uri = tracing::field::Empty)
          .entered();

        // Request uri
        let webview_request = args.Request()?;

        // Request uri
        let uri = {
          let mut uri = PWSTR::null();
          webview_request.Uri(&mut uri)?;
          take_pwstr(uri)
        };
        #[cfg(feature = "tracing")]
        span.record("uri", &uri);

        if let Some((custom_protocol, custom_protocol_handler)) = custom_protocols
          .iter()
          .find(|(protocol, _)| custom_protocol_workaround::is_work_around_uri(&uri, http_or_https, protocol))
        {
          let request = match Self::prepare_request(http_or_https, custom_protocol, &webview_request, &uri)
          {
            Ok(req) => req,
            Err(e) => {
              let err_response = Self::prepare_web_request_err(&env, e)?;
              args.SetResponse(&err_response)?;
              return Ok(());
            }
          };

          let env = env.clone();
          let deferral = args.GetDeferral();

          let async_responder = Box::new(move |sent_response| {
            let handler = move || {
              match Self::prepare_web_request_response(&env, &sent_response) {
                Ok(response) => {
                  let _ = args.SetResponse(&response);
                }
                Err(e) => {
                  if let Ok(err_response) = Self::prepare_web_request_err(&env, e) {
                    let _ = args.SetResponse(&err_response);
                  }
                }
              }

              if let Ok(deferral) = &deferral {
                let _ = deferral.Complete();
              }
            };

            if std::thread::current().id() == main_thread_id {
              handler();
            } else {
              Self::dispatch_handler(hwnd, handler);
            }
          });

          #[cfg(feature = "tracing")]
          let _span = tracing::info_span!("wry::custom_protocol::call_handler").entered();
          custom_protocol_handler(
            &webview_id,
            request,
            RequestAsyncResponder {
              responder: async_responder,
            },
          );
        }

        Ok(())
      })),
      token,
    )?;

    Self::attach_main_thread_dispatcher(hwnd);

    Ok(())
  }

  #[inline]
  unsafe fn prepare_request(
    http_or_https: &'static str,
    custom_protocol: &str,
    webview_request: &ICoreWebView2WebResourceRequest,
    webview_request_uri: &str,
  ) -> Result<http::Request<Vec<u8>>> {
    let mut request = Request::builder();

    // Request method (GET, POST, PUT etc..)
    let mut method = PWSTR::null();
    webview_request.Method(&mut method)?;
    let method = take_pwstr(method);
    request = request.method(method.as_str());

    // Get all headers from the request
    let headers = webview_request.Headers()?.GetIterator()?;
    let mut has_current = BOOL::default();
    headers.HasCurrentHeader(&mut has_current)?;
    while has_current.as_bool() {
      let mut key = PWSTR::null();
      let mut value = PWSTR::null();
      headers.GetCurrentHeader(&mut key, &mut value)?;

      let (key, value) = (take_pwstr(key), take_pwstr(value));
      request = request.header(&key, &value);

      headers.MoveNext(&mut has_current)?;
    }

    // Get the body if available
    let mut body_sent = Vec::new();
    if let Ok(content) = webview_request.Content() {
      let mut buffer: [u8; 1024] = [0; 1024];
      loop {
        let mut cb_read = 0;
        let content: IStream = content.cast()?;
        content
          .Read(
            buffer.as_mut_ptr() as *mut _,
            buffer.len() as u32,
            Some(&mut cb_read),
          )
          .ok()?;

        if cb_read == 0 {
          break;
        }

        body_sent.extend_from_slice(&buffer[..(cb_read as usize)]);
      }
    }

    // Undo the protocol workaround when giving path to resolver
    let path = custom_protocol_workaround::revert_uri_work_around(
      webview_request_uri,
      http_or_https,
      custom_protocol,
    );

    let request = request.uri(&path).body(body_sent)?;

    Ok(request)
  }

  #[inline]
  unsafe fn prepare_web_request_response(
    env: &ICoreWebView2Environment,
    sent_response: &HttpResponse<Cow<'static, [u8]>>,
  ) -> windows::core::Result<ICoreWebView2WebResourceResponse> {
    let content = sent_response.body();

    let status = sent_response.status();
    let status_code = status.as_u16();
    let status = HSTRING::from(status.canonical_reason().unwrap_or("OK"));

    let mut headers_map = String::new();
    for (name, value) in sent_response.headers().iter() {
      let header_key = name.to_string();
      if let Ok(value) = value.to_str() {
        let _ = writeln!(headers_map, "{}: {}", header_key, value);
      }
    }
    let headers_map = HSTRING::from(headers_map);

    let mut stream = None;
    if !content.is_empty() {
      stream = SHCreateMemStream(Some(content));
    }

    env.CreateWebResourceResponse(stream.as_ref(), status_code as i32, &status, &headers_map)
  }

  #[inline]
  unsafe fn prepare_web_request_err<T: ToString>(
    env: &ICoreWebView2Environment,
    err: T,
  ) -> windows::core::Result<ICoreWebView2WebResourceResponse> {
    let status = StatusCode::BAD_REQUEST;
    let status_code = status.as_u16();
    let status = HSTRING::from(status.canonical_reason().unwrap_or("Bad Request"));
    let error = HSTRING::from(err.to_string());
    env.CreateWebResourceResponse(None, status_code as i32, &status, &error)
  }

  /// Send `function` to run on `hwnd`'s thread
  ///
  /// ## SAFETY:
  ///
  /// This function doesn't force a `Send` to make it easier to use,
  /// the caller must call this function on the same thread as `hwnd`
  /// or ensure the function is safe to send to and called on `hwnd`'s thread
  #[inline]
  unsafe fn dispatch_handler<F>(hwnd: HWND, function: F)
  where
    F: FnOnce() + 'static,
  {
    // We double-box because the first box is a fat pointer.
    let boxed = Box::new(function) as Box<dyn FnOnce()>;
    let boxed2: Box<Box<dyn FnOnce()>> = Box::new(boxed);

    let raw = Box::into_raw(boxed2);

    let _res = PostMessageW(Some(hwnd), *EXEC_MSG_ID, WPARAM(raw as _), LPARAM(0));

    #[cfg(any(debug_assertions, feature = "tracing"))]
    if let Err(err) = _res {
      let msg = format!(
        "PostMessage failed ; is the messages queue full? Error code {} - {}",
        err.code(),
        err.message()
      );
      #[cfg(feature = "tracing")]
      tracing::error!("{msg}");
      #[cfg(debug_assertions)]
      eprintln!("{msg}");
    }
  }

  unsafe extern "system" fn main_thread_dispatcher_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uidsubclass: usize,
    _dwrefdata: usize,
  ) -> LRESULT {
    if msg == *EXEC_MSG_ID {
      let function: Box<Box<dyn FnOnce()>> = Box::from_raw(wparam.0 as *mut _);
      function();
      let _ = RedrawWindow(Some(hwnd), None, None, RDW_INTERNALPAINT);
      return LRESULT(0);
    }

    DefSubclassProc(hwnd, msg, wparam, lparam)
  }

  unsafe fn attach_main_thread_dispatcher(hwnd: HWND) {
    let _ = SetWindowSubclass(
      hwnd,
      Some(Self::main_thread_dispatcher_proc),
      MAIN_THREAD_DISPATCHER_SUBCLASS_ID as _,
      0,
    );
  }

  fn parent_bounds(hwnd: HWND) -> Result<PhysicalSize<i32>> {
    let _dpi_context = util::WindowDpiContextGuard::enter(hwnd);
    let mut client_rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client_rect)? };
    Ok(PhysicalSize::new(
      client_rect.right - client_rect.left,
      client_rect.bottom - client_rect.top,
    ))
  }

  unsafe extern "system" fn parent_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uidsubclass: usize,
    dwrefdata: usize,
  ) -> LRESULT {
    match msg {
      WM_SIZE => {
        if wparam.0 != SIZE_MINIMIZED as usize {
          let controller = dwrefdata as *mut ICoreWebView2Controller;

          // Keep the bounds read and the writes below in the same coordinate space. The guard is
          // scoped to this block so it is restored before `DefSubclassProc` runs below.
          let _dpi_context = util::WindowDpiContextGuard::enter(hwnd);
          if let Ok(PhysicalSize { width, height }) = Self::parent_bounds(hwnd) {
            let _ = (*controller).SetBounds(RECT {
              left: 0,
              top: 0,
              right: width,
              bottom: height,
            });

            let mut hwnd = HWND::default();
            if (*controller).ParentWindow(&mut hwnd).is_ok() {
              let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                width,
                height,
                SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOZORDER,
              );
            }
          }
        }
      }

      WM_SETFOCUS | WM_ENTERSIZEMOVE => {
        let controller = dwrefdata as *mut ICoreWebView2Controller;
        let _ = (*controller).MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
      }

      msg if msg == WM_MOVE || msg == WM_MOVING => {
        let controller = dwrefdata as *mut ICoreWebView2Controller;
        let _ = (*controller).NotifyParentWindowPositionChanged();
      }

      msg if msg == WM_DESTROY || msg == PARENT_DESTROY_MESSAGE => {
        // check if `dwrefdata` is null to avoid double-freeing the controller
        if !(dwrefdata as *mut ()).is_null() {
          drop(Box::from_raw(dwrefdata as *mut ICoreWebView2Controller));

          // update `dwrefdata` to null to avoid double-freeing the controller
          let _ = SetWindowSubclass(
            hwnd,
            Some(Self::parent_subclass_proc),
            PARENT_SUBCLASS_ID as _,
            std::ptr::null::<()>() as _,
          );
        }
      }

      _ => (),
    }

    DefSubclassProc(hwnd, msg, wparam, lparam)
  }

  #[inline]
  unsafe fn attach_parent_subclass(parent: HWND, controller: &ICoreWebView2Controller) {
    let _ = SetWindowSubclass(
      parent,
      Some(Self::parent_subclass_proc),
      PARENT_SUBCLASS_ID as _,
      Box::into_raw(Box::new(controller.clone())) as _,
    );
  }

  #[inline]
  unsafe fn dettach_parent_subclass(parent: HWND) {
    SendMessageW(parent, PARENT_DESTROY_MESSAGE, None, None);
    let _ = RemoveWindowSubclass(
      parent,
      Some(Self::parent_subclass_proc),
      PARENT_SUBCLASS_ID as _,
    );
  }

  #[inline]
  fn execute_script(
    webview: &ICoreWebView2,
    js: &str,
    callback: impl FnOnce(String) + Send + 'static,
  ) -> windows::core::Result<()> {
    unsafe {
      #[cfg(feature = "tracing")]
      let span = tracing::debug_span!("wry::eval").entered();
      let js = HSTRING::from(js);
      webview.ExecuteScript(
        &js,
        &ExecuteScriptCompletedHandler::create(Box::new(|_, res| {
          #[cfg(feature = "tracing")]
          drop(span);
          callback(res);
          Ok(())
        })),
      )
    }
  }

  #[inline]
  fn url_from_webview(webview: &ICoreWebView2) -> windows::core::Result<String> {
    let mut pwstr = PWSTR::null();
    unsafe { webview.Source(&mut pwstr)? };
    Ok(take_pwstr(pwstr))
  }

  #[inline]
  unsafe fn load_extensions(webview: &ICoreWebView2, extension_path: &PathBuf) -> Result<()> {
    let profile = webview
      .cast::<ICoreWebView2_13>()?
      .Profile()?
      .cast::<ICoreWebView2Profile7>()?;

    // Iterate over all folders in the extension path
    for entry in fs::read_dir(extension_path)? {
      let path = entry?.path();
      let path_hs = HSTRING::from(path.as_path());
      let handler = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(|_, _| Ok(())));

      profile.AddBrowserExtension(&path_hs, &handler)?;
    }

    Ok(())
  }
}

/// Public APIs
impl InnerWebView {
  pub fn id(&self) -> crate::WebViewId<'_> {
    &self.id
  }

  #[inline]
  pub fn hwnd(&self) -> HWND {
    self.hwnd
  }

  pub fn controller(&self) -> Option<ICoreWebView2Controller> {
    // The controller is intentionally optional: for embedded plug-in editors, construction returns
    // before WebView2 calls back so hosts do not re-enter lifecycle code through a nested pump.
    self.state.borrow().controller.clone()
  }

  pub fn environment(&self) -> Option<ICoreWebView2Environment> {
    self.state.borrow().env.clone()
  }

  pub fn webview(&self) -> Option<ICoreWebView2> {
    self.state.borrow().webview.clone()
  }

  pub fn set_keyboard_event_routing(
    &self,
    routing: crate::KeyboardEventRouting<u32>,
  ) -> Result<()> {
    let should_install = {
      let state = self.state.borrow_mut();
      *state.keyboard_event_routing.borrow_mut() = routing;
      state.webview.is_some() && !state.keyboard_routing_installed
    };

    if should_install {
      unsafe {
        keyboard_routing::install(
          *self.parent.borrow(),
          self.hwnd,
          self.state.borrow().keyboard_event_routing.clone(),
        );
      }
      self.state.borrow_mut().keyboard_routing_installed = true;
    }

    Ok(())
  }

  pub fn eval(
    &self,
    js: &str,
    callback: Option<impl FnOnce(String) + Send + 'static>,
  ) -> Result<()> {
    if let Some(webview) = self.state.borrow().webview.clone() {
      if let Some(callback) = callback {
        Self::execute_script(&webview, js, callback)?
      } else {
        Self::execute_script(&webview, js, |_| ())?
      }
    }
    Ok(())
  }

  pub fn url(&self) -> Result<String> {
    if let Some(webview) = self.state.borrow().webview.clone() {
      Self::url_from_webview(&webview).map_err(Into::into)
    } else {
      Ok(String::new())
    }
  }

  pub fn zoom(&self, scale_factor: f64) -> Result<()> {
    let (controller, text_scale) = {
      let state = self.state.borrow();
      (state.controller.clone(), state.text_scale)
    };
    if let Some(controller) = controller {
      unsafe { controller.SetZoomFactor(scale_factor / text_scale) }.map_err(Into::into)
    } else {
      Ok(())
    }
  }

  pub fn load_url(&self, url: &str) -> Result<()> {
    if let Some(webview) = self.state.borrow().webview.clone() {
      let url = HSTRING::from(url);
      unsafe { webview.Navigate(&url) }.map_err(Into::into)
    } else {
      // Hosts can ask for navigation immediately after `new_as_child`; remember the latest request
      // and apply it when WebView2 finishes creating the real webview.
      self.state.borrow_mut().pending_navigation = Some(PendingNavigation::Url(url.to_string()));
      Ok(())
    }
  }

  pub fn load_url_with_headers(&self, url: &str, headers: http::HeaderMap) -> Result<()> {
    let (env, webview) = {
      let state = self.state.borrow();
      (state.env.clone(), state.webview.clone())
    };

    if let (Some(env), Some(webview)) = (env, webview) {
      load_url_with_headers(&webview, &env, url, headers)
    } else {
      self.state.borrow_mut().pending_navigation =
        Some(PendingNavigation::UrlWithHeaders(url.to_string(), headers));
      Ok(())
    }
  }

  pub fn load_html(&self, html: &str) -> Result<()> {
    if let Some(webview) = self.state.borrow().webview.clone() {
      let html = HSTRING::from(html);
      unsafe { webview.NavigateToString(&html) }.map_err(Into::into)
    } else {
      self.state.borrow_mut().pending_navigation = Some(PendingNavigation::Html(html.to_string()));
      Ok(())
    }
  }

  pub fn reload(&self) -> Result<()> {
    if let Some(webview) = self.state.borrow().webview.clone() {
      unsafe { webview.Reload() }.map_err(Into::into)
    } else {
      Ok(())
    }
  }

  pub fn bounds(&self) -> Result<Rect> {
    let _dpi_context = util::WindowDpiContextGuard::enter(self.hwnd);
    let mut bounds = Rect::default();
    let mut rect = RECT::default();
    if self.is_child {
      unsafe { GetClientRect(self.hwnd, &mut rect)? };

      let position_point = &mut [POINT {
        x: rect.left,
        y: rect.top,
      }];
      unsafe { MapWindowPoints(Some(self.hwnd), Some(*self.parent.borrow()), position_point) };

      bounds.position = PhysicalPosition::new(position_point[0].x, position_point[0].y).into();
    } else if let Some(controller) = self.state.borrow().controller.clone() {
      unsafe { controller.Bounds(&mut rect) }?;
    } else {
      unsafe { GetClientRect(self.hwnd, &mut rect)? };
    }

    bounds.size = PhysicalSize::new(rect.right - rect.left, rect.bottom - rect.top).into();

    Ok(bounds)
  }

  pub fn set_bounds_inner(
    &self,
    size: PhysicalSize<i32>,
    position: PhysicalPosition<i32>,
  ) -> Result<()> {
    if let Some(controller) = self.state.borrow().controller.clone() {
      return Self::apply_bounds(self.hwnd, &controller, size, position);
    }

    let _dpi_context = util::WindowDpiContextGuard::enter(self.hwnd);

    // Some DAWs resize the embedded editor immediately after construction. Move the container HWND
    // now so host layout is correct, then apply WebView2 bounds once the controller exists.
    self.state.borrow_mut().pending_bounds = Some((size, position));
    unsafe {
      SetWindowPos(
        self.hwnd,
        None,
        position.x,
        position.y,
        size.width,
        size.height,
        SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOZORDER,
      )?;
    }

    Ok(())
  }

  pub fn set_bounds(&self, bounds: Rect) -> Result<()> {
    let dpi = unsafe { util::hwnd_dpi(self.hwnd) };
    let scale_factor = util::dpi_to_scale_factor(dpi);
    let size = bounds.size.to_physical::<i32>(scale_factor);
    let position = bounds.position.to_physical(scale_factor);
    self.set_bounds_inner(size, position)?;
    Ok(())
  }

  fn resize_to_parent(&self) -> crate::Result<()> {
    let parent_bounds = Self::parent_bounds(*self.parent.borrow())?;
    self.set_bounds_inner(parent_bounds, (0, 0).into())
  }

  pub fn set_visible(&self, visible: bool) -> Result<()> {
    let controller = {
      let mut state = self.state.borrow_mut();
      state.visible = visible;
      state.controller.clone()
    };

    unsafe {
      let _ = ShowWindow(
        self.hwnd,
        match visible {
          true => SW_SHOW,
          false => SW_HIDE,
        },
      );

      if let Some(controller) = controller {
        controller.SetIsVisible(visible)?;
      }
    }

    Ok(())
  }

  pub fn focus(&self) -> Result<()> {
    if let Some(controller) = self.state.borrow().controller.clone() {
      unsafe {
        controller
          .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
          .map_err(Into::into)
      }
    } else {
      Ok(())
    }
  }

  pub fn focus_parent(&self) -> Result<()> {
    unsafe {
      let parent = *self.parent.borrow();
      if parent != HWND::default() {
        SetFocus(Some(parent))?;
      }
    }

    Ok(())
  }

  unsafe fn cookie_from_win32(cookie: ICoreWebView2Cookie) -> Result<cookie::Cookie<'static>> {
    let mut name = PWSTR::null();
    cookie.Name(&mut name)?;
    let name = take_pwstr(name);

    let mut value = PWSTR::null();
    cookie.Value(&mut value)?;
    let value = take_pwstr(value);

    let mut cookie_builder = cookie::CookieBuilder::new(name, value);

    let mut domain = PWSTR::null();
    cookie.Domain(&mut domain)?;
    cookie_builder = cookie_builder.domain(take_pwstr(domain));

    let mut path = PWSTR::null();
    cookie.Path(&mut path)?;
    cookie_builder = cookie_builder.path(take_pwstr(path));

    let mut http_only: BOOL = false.into();
    cookie.IsHttpOnly(&mut http_only)?;
    cookie_builder = cookie_builder.http_only(http_only.as_bool());

    let mut secure: BOOL = false.into();
    cookie.IsSecure(&mut secure)?;
    cookie_builder = cookie_builder.secure(secure.as_bool());

    let mut same_site = COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX;
    cookie.SameSite(&mut same_site)?;
    let same_site = match same_site {
      COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX => cookie::SameSite::Lax,
      COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT => cookie::SameSite::Strict,
      COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE => cookie::SameSite::None,
      _ => cookie::SameSite::None,
    };
    cookie_builder = cookie_builder.same_site(same_site);

    let mut is_session: BOOL = false.into();
    cookie.IsSession(&mut is_session)?;

    let mut expires = 0.0;
    cookie.Expires(&mut expires)?;

    let expires = match expires {
      _ if expires == -1.0 || is_session.as_bool() => Some(cookie::Expiration::Session),
      datetime => cookie::time::OffsetDateTime::from_unix_timestamp(datetime as _)
        .ok()
        .map(cookie::Expiration::DateTime),
    };
    if let Some(expires) = expires {
      cookie_builder = cookie_builder.expires(expires);
    }

    Ok(cookie_builder.build())
  }

  unsafe fn cookie_into_win32(
    cookie_manager: &ICoreWebView2CookieManager,
    cookie: &cookie::Cookie<'_>,
  ) -> windows::core::Result<ICoreWebView2Cookie> {
    let name = HSTRING::from(cookie.name());
    let value = HSTRING::from(cookie.value());
    let domain = match cookie.domain() {
      Some(domain) => HSTRING::from(domain),
      None => HSTRING::new(),
    };
    let path = match cookie.path() {
      Some(path) => HSTRING::from(path),
      None => HSTRING::new(),
    };

    let win32_cookie = cookie_manager.CreateCookie(&name, &value, &domain, &path)?;

    let expires = if let Some(max_age) = cookie.max_age() {
      let expires_ = cookie::time::OffsetDateTime::now_utc()
        .saturating_add(max_age)
        .unix_timestamp();
      Some(expires_)
    } else {
      cookie.expires_datetime().map(|dt| dt.unix_timestamp())
    };
    if let Some(expires) = expires {
      win32_cookie.SetExpires(expires as f64)?;
    }

    if let Some(http_only) = cookie.http_only() {
      win32_cookie.SetIsHttpOnly(http_only)?;
    }

    if let Some(same_site) = cookie.same_site() {
      let same_site = match same_site {
        cookie::SameSite::Lax => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_LAX,
        cookie::SameSite::Strict => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_STRICT,
        cookie::SameSite::None => COREWEBVIEW2_COOKIE_SAME_SITE_KIND_NONE,
      };
      win32_cookie.SetSameSite(same_site)?;
    }

    if let Some(secure) = cookie.secure() {
      win32_cookie.SetIsSecure(secure)?;
    }

    Ok(win32_cookie)
  }

  pub fn cookies_for_url(&self, url: &str) -> Result<Vec<cookie::Cookie<'static>>> {
    let uri = HSTRING::from(url);
    self.cookies_inner(PCWSTR::from_raw(uri.as_ptr()))
  }

  pub fn cookies(&self) -> Result<Vec<cookie::Cookie<'static>>> {
    self.cookies_inner(PCWSTR::null())
  }

  fn cookies_inner(&self, uri: PCWSTR) -> Result<Vec<cookie::Cookie<'static>>> {
    let (tx, rx) = mpsc::channel();

    let Some(webview) = self.state.borrow().webview.clone() else {
      return Ok(Vec::new());
    };
    let webview = webview.cast::<ICoreWebView2_2>()?;
    unsafe {
      webview.CookieManager()?.GetCookies(
        uri,
        // we don't use GetCookiesCompletedHandler::wait_for_async
        // as it uses an mspc::channel under the hood, so we can avoid using two channels
        // by manually creating the callback handler and use webview2_com::with_with_bump
        &GetCookiesCompletedHandler::create(Box::new(move |error_code, cookies| {
          let result = (move || {
            error_code?;

            let cookies = if let Some(cookies) = cookies {
              let mut count = 0;
              cookies.Count(&mut count)?;

              let mut out = Vec::with_capacity(count as _);

              for idx in 0..count {
                let cookie = cookies.GetValueAtIndex(idx)?;

                if let Ok(cookie) = Self::cookie_from_win32(cookie) {
                  out.push(cookie)
                }
              }

              out
            } else {
              Vec::new()
            };
            Ok(cookies)
          })();

          tx.send(result)
            .map_err(|_| windows::core::Error::from(E_UNEXPECTED))
        })),
      )?;
    }

    webview2_com::wait_with_pump(rx)?
  }

  pub fn set_cookie(&self, cookie: &cookie::Cookie<'_>) -> Result<()> {
    let Some(webview) = self.state.borrow().webview.clone() else {
      return Ok(());
    };
    let webview = webview.cast::<ICoreWebView2_2>()?;
    unsafe {
      let cookie_manager = webview.CookieManager()?;
      let cookie = Self::cookie_into_win32(&cookie_manager, cookie)?;
      cookie_manager.AddOrUpdateCookie(&cookie)?;
    }
    Ok(())
  }

  pub fn delete_cookie(&self, cookie: &cookie::Cookie<'_>) -> Result<()> {
    let Some(webview) = self.state.borrow().webview.clone() else {
      return Ok(());
    };
    let webview = webview.cast::<ICoreWebView2_2>()?;
    unsafe {
      let cookie_manager = webview.CookieManager()?;
      let cookie = Self::cookie_into_win32(&cookie_manager, cookie)?;
      cookie_manager.DeleteCookie(&cookie)?;
    }
    Ok(())
  }

  pub fn reparent(&self, parent: isize) -> Result<()> {
    let parent = HWND(parent as _);

    unsafe {
      SetParent(self.hwnd, Some(parent))?;

      if !self.is_child {
        Self::dettach_parent_subclass(*self.parent.borrow());
        if let Some(controller) = self.state.borrow().controller.clone() {
          Self::attach_parent_subclass(parent, &controller);
        }

        *self.parent.borrow_mut() = parent;

        let parent_bounds = Self::parent_bounds(parent)?;

        self.set_bounds_inner(parent_bounds, (0, 0).into())?;
      }
    }

    Ok(())
  }

  pub fn print(&self) -> Result<()> {
    self.eval(
      "window.print()",
      None::<Box<dyn FnOnce(String) + Send + 'static>>,
    )
  }

  pub fn clear_all_browsing_data(&self) -> Result<()> {
    if let Some(webview) = self.state.borrow().webview.clone() {
      unsafe {
        webview
          .cast::<ICoreWebView2_13>()?
          .Profile()?
          .cast::<ICoreWebView2Profile2>()?
          .ClearBrowsingDataAll(&ClearBrowsingDataCompletedHandler::create(Box::new(
            move |_| Ok(()),
          )))
          .map_err(Into::into)
      }
    } else {
      Ok(())
    }
  }

  pub fn set_theme(&self, theme: Theme) -> Result<()> {
    if let Some(webview) = self.state.borrow().webview.clone() {
      unsafe { set_theme(&webview, theme) }
    } else {
      Ok(())
    }
  }

  pub fn set_background_color(&self, background_color: RGBA) -> Result<()> {
    if let Some(controller) = self.state.borrow().controller.clone() {
      unsafe { set_background_color(&controller, background_color) }
    } else {
      Ok(())
    }
  }

  pub fn set_memory_usage_level(&self, level: MemoryUsageLevel) -> Result<()> {
    let Some(webview) = self.state.borrow().webview.clone() else {
      return Ok(());
    };
    let webview = webview.cast::<ICoreWebView2_19>()?;
    // https://learn.microsoft.com/en-us/dotnet/api/microsoft.web.webview2.core.corewebview2memoryusagetargetlevel
    let level = match level {
      MemoryUsageLevel::Normal => 0,
      MemoryUsageLevel::Low => 1,
    };
    let level = COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL(level);
    unsafe { webview.SetMemoryUsageTargetLevel(level).map_err(Into::into) }
  }

  #[cfg(any(debug_assertions, feature = "devtools"))]
  pub fn open_devtools(&self) {
    if let Some(webview) = self.state.borrow().webview.clone() {
      let _ = unsafe { webview.OpenDevToolsWindow() };
    }
  }

  #[cfg(any(debug_assertions, feature = "devtools"))]
  pub fn close_devtools(&self) {}

  #[cfg(any(debug_assertions, feature = "devtools"))]
  pub fn is_devtools_open(&self) -> bool {
    false
  }
}

/// The scrollbar style to use in the webview.
#[derive(Clone, Copy, Default)]
pub enum ScrollBarStyle {
  #[default]
  /// The browser default scrollbar style.
  Default,

  /// Fluent UI style overlay scrollbars.
  FluentOverlay,
}

#[inline]
fn load_url_with_headers(
  webview: &ICoreWebView2,
  env: &ICoreWebView2Environment,
  url: &str,
  headers: http::HeaderMap,
) -> Result<()> {
  let url = HSTRING::from(url);

  let headers_map = {
    let mut headers_map = String::new();
    for (name, value) in headers.iter() {
      let header_key = name.to_string();
      if let Ok(value) = value.to_str() {
        let _ = writeln!(headers_map, "{}: {}", header_key, value);
      }
    }
    HSTRING::from(headers_map)
  };

  unsafe {
    let env = env.cast::<ICoreWebView2Environment9>()?;
    let method = HSTRING::from("GET");
    if let Ok(request) = env.CreateWebResourceRequest(&url, &method, None, &headers_map) {
      let webview: ICoreWebView2_10 = webview.cast()?;
      webview.NavigateWithWebResourceRequest(&request)?;
    }
  };

  Ok(())
}

#[inline]
unsafe fn set_background_color(
  controller: &ICoreWebView2Controller,
  background_color: RGBA,
) -> Result<()> {
  let (r, g, b, mut a) = background_color;
  if is_windows_7() || a != 0 {
    a = 255;
  }

  let controller2: ICoreWebView2Controller2 = controller.cast()?;
  controller2
    .SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
      R: r,
      G: g,
      B: b,
      A: a,
    })
    .map_err(Into::into)
}

#[inline]
unsafe fn set_theme(webview: &ICoreWebView2, theme: Theme) -> Result<()> {
  let webview = webview.cast::<ICoreWebView2_13>()?;
  let profile = webview.Profile()?;
  profile
    .SetPreferredColorScheme(match theme {
      Theme::Dark => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
      Theme::Light => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
      Theme::Auto => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_AUTO,
    })
    .map_err(Into::into)
}

pub fn platform_webview_version() -> Result<String> {
  let mut versioninfo = PWSTR::null();
  unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut versioninfo) }?;
  Ok(take_pwstr(versioninfo))
}

#[inline]
fn is_windows_7() -> bool {
  let v = windows_version::OsVersion::current();
  // windows 7 is 6.1
  v.major == 6 && v.minor == 1
}
