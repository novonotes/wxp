//! Keep the diagnostic labels separate from the upstream builder so they survive
//! WebView2 backend updates and remain available to cross-platform observers.

/// The failed operation in asynchronous WebView2 setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebView2CreationStage {
  /// Create the browser environment.
  Environment,
  /// Create or configure the controller options.
  ControllerOptions,
  /// Request or complete controller creation.
  Controller,
  /// Initialize the WebView after the controller becomes available.
  Initialization,
  /// Register the document initialization script.
  InitializationScript,
  /// Submit the first navigation, including a queued request that replaced the builder URL.
  InitialNavigation,
}

impl WebView2CreationStage {
  /// Stable labels let diagnostics correlate failures across versions.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Environment => "environment",
      Self::ControllerOptions => "controller_options",
      Self::Controller => "controller",
      Self::Initialization => "initialization",
      Self::InitializationScript => "initialization_script",
      Self::InitialNavigation => "initial_navigation",
    }
  }
}
