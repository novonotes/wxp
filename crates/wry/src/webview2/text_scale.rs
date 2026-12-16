// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Keeps embedded Windows editors within the native bounds supplied by their hosts.
//! Window-filling WebViews use the system text scale for accessibility.

use std::{cell::RefCell, rc::Rc};

use webview2_com::{
  Microsoft::Web::WebView2::Win32::{ICoreWebView2Controller, ICoreWebView2Controller3},
  RasterizationScaleChangedEventHandler,
};
use windows::{core::Interface, Win32::Foundation::E_NOINTERFACE, UI::ViewManagement::UISettings};

use super::{EventRegistrationToken, WebViewState};

pub(super) fn configure(controller: &ICoreWebView2Controller, state: &Rc<RefCell<WebViewState>>) {
  if let Err(error) = install(controller, state) {
    log::warn!("Could not configure Windows text scaling compensation in WebView2: {error:?}");
  }
}

fn install(
  controller: &ICoreWebView2Controller,
  state: &Rc<RefCell<WebViewState>>,
) -> windows::core::Result<()> {
  let settings = UISettings::new()?;
  // Initial compensation only needs the base controller. Older runtimes can apply it even
  // when they cannot report later changes to the rasterization scale.
  update(controller, &settings, state)?;
  let controller3 = match controller.cast::<ICoreWebView2Controller3>() {
    Ok(controller) => controller,
    Err(error) if error.code() == E_NOINTERFACE => return Ok(()),
    Err(error) => return Err(error),
  };

  let state = Rc::downgrade(state);
  // The controller owns this handler. A weak reference keeps it from retaining the editor.
  unsafe {
    controller3.add_RasterizationScaleChanged(
      &RasterizationScaleChangedEventHandler::create(Box::new(move |controller, _| {
        if let (Some(controller), Some(state)) = (controller, state.upgrade()) {
          update(&controller, &settings, &state)?;
        }
        Ok(())
      })),
      &mut EventRegistrationToken::default(),
    )
  }
}

fn update(
  controller: &ICoreWebView2Controller,
  settings: &UISettings,
  state: &RefCell<WebViewState>,
) -> windows::core::Result<()> {
  let text_scale = settings.TextScaleFactor()?;
  let previous = state.borrow().text_scale;
  if previous == text_scale {
    return Ok(());
  }
  // WebView2 includes text scaling in its rasterization scale. Counteract just the text scale
  // with page zoom so monitor moves still use WebView2's automatic DPI tracking.
  let mut zoom = 1.0;
  unsafe {
    controller.ZoomFactor(&mut zoom)?;
    controller.SetZoomFactor(zoom * previous / text_scale)?;
  }
  state.borrow_mut().text_scale = text_scale;
  Ok(())
}

pub(super) fn set_zoom(state: &RefCell<WebViewState>, scale_factor: f64) -> crate::Result<()> {
  let (controller, text_scale) = {
    let state = state.borrow();
    (state.controller.clone(), state.text_scale)
  };
  if let Some(controller) = controller {
    unsafe { controller.SetZoomFactor(scale_factor / text_scale) }?;
  }
  Ok(())
}
