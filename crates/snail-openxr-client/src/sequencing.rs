use std::fmt;

/// Coarse OpenXR session signals relevant to M5 resource ownership.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionSignal {
    Ready,
    Stopping,
    Exiting,
    LossPending,
    Other,
}

/// Side effect the OpenXR integration must perform for a session signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionCommand {
    None,
    Begin,
    End,
    Exit,
}

/// Minimal session state used to make begin/end ownership explicit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SessionLifecycle {
    running: bool,
    terminal: bool,
}

impl SessionLifecycle {
    pub const fn new() -> Self {
        Self {
            running: false,
            terminal: false,
        }
    }

    pub const fn is_running(self) -> bool {
        self.running
    }

    pub const fn is_terminal(self) -> bool {
        self.terminal
    }

    pub fn apply(&mut self, signal: SessionSignal) -> SessionCommand {
        if self.terminal {
            return SessionCommand::None;
        }

        match signal {
            SessionSignal::Ready if !self.running => {
                self.running = true;
                SessionCommand::Begin
            }
            SessionSignal::Stopping if self.running => {
                self.running = false;
                SessionCommand::End
            }
            SessionSignal::Exiting | SessionSignal::LossPending => {
                self.running = false;
                self.terminal = true;
                SessionCommand::Exit
            }
            _ => SessionCommand::None,
        }
    }
}

/// Ownership stage of a single OpenXR frame and its optional swapchain image.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FrameStage {
    #[default]
    Idle,
    Waited,
    Begun,
    ImageAcquired,
    ImageWaited,
    RenderSubmitted,
    ImageReleased,
}

/// Error produced when an OpenXR frame operation is attempted out of order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameOrderError {
    pub operation: &'static str,
    pub expected: FrameStage,
    pub actual: FrameStage,
}

impl fmt::Display for FrameOrderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} requires {:?}, but the frame is {:?}",
            self.operation, self.expected, self.actual
        )
    }
}

impl std::error::Error for FrameOrderError {}

/// Allocation-free checker for `wait → begin → acquire → wait → submit → release → end`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameSequencer {
    stage: FrameStage,
}

impl FrameSequencer {
    pub const fn new() -> Self {
        Self {
            stage: FrameStage::Idle,
        }
    }

    pub const fn stage(self) -> FrameStage {
        self.stage
    }

    pub fn wait_frame(&mut self) -> Result<(), FrameOrderError> {
        self.advance("xrWaitFrame", FrameStage::Idle, FrameStage::Waited)
    }

    pub fn begin_frame(&mut self) -> Result<(), FrameOrderError> {
        self.advance("xrBeginFrame", FrameStage::Waited, FrameStage::Begun)
    }

    pub fn acquire_image(&mut self) -> Result<(), FrameOrderError> {
        self.advance(
            "xrAcquireSwapchainImage",
            FrameStage::Begun,
            FrameStage::ImageAcquired,
        )
    }

    pub fn wait_image(&mut self) -> Result<(), FrameOrderError> {
        self.advance(
            "xrWaitSwapchainImage",
            FrameStage::ImageAcquired,
            FrameStage::ImageWaited,
        )
    }

    pub fn submit_render(&mut self) -> Result<(), FrameOrderError> {
        self.advance(
            "Vulkan queue submission",
            FrameStage::ImageWaited,
            FrameStage::RenderSubmitted,
        )
    }

    pub fn release_image(&mut self) -> Result<(), FrameOrderError> {
        self.advance(
            "xrReleaseSwapchainImage",
            FrameStage::RenderSubmitted,
            FrameStage::ImageReleased,
        )
    }

    pub fn end_frame(&mut self) -> Result<(), FrameOrderError> {
        self.advance("xrEndFrame", FrameStage::ImageReleased, FrameStage::Idle)
    }

    pub fn end_frame_without_image(&mut self) -> Result<(), FrameOrderError> {
        self.advance(
            "xrEndFrame without layers",
            FrameStage::Begun,
            FrameStage::Idle,
        )
    }

    /// Forgets local bookkeeping only after the native session is being torn down.
    pub fn reset_for_session_teardown(&mut self) {
        self.stage = FrameStage::Idle;
    }

    fn advance(
        &mut self,
        operation: &'static str,
        expected: FrameStage,
        next: FrameStage,
    ) -> Result<(), FrameOrderError> {
        if self.stage != expected {
            return Err(FrameOrderError {
                operation,
                expected,
                actual: self.stage,
            });
        }
        self.stage = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lifecycle_emits_begin_and_end_once() {
        let mut lifecycle = SessionLifecycle::new();
        assert_eq!(lifecycle.apply(SessionSignal::Other), SessionCommand::None);
        assert_eq!(lifecycle.apply(SessionSignal::Ready), SessionCommand::Begin);
        assert!(lifecycle.is_running());
        assert_eq!(lifecycle.apply(SessionSignal::Ready), SessionCommand::None);
        assert_eq!(
            lifecycle.apply(SessionSignal::Stopping),
            SessionCommand::End
        );
        assert!(!lifecycle.is_running());
        assert_eq!(
            lifecycle.apply(SessionSignal::Stopping),
            SessionCommand::None
        );
        assert_eq!(lifecycle.apply(SessionSignal::Ready), SessionCommand::Begin);
        assert!(lifecycle.is_running());
    }

    #[test]
    fn terminal_session_signal_suppresses_later_commands() {
        let mut lifecycle = SessionLifecycle::new();
        assert_eq!(
            lifecycle.apply(SessionSignal::LossPending),
            SessionCommand::Exit
        );
        assert!(lifecycle.is_terminal());
        assert_eq!(lifecycle.apply(SessionSignal::Ready), SessionCommand::None);
    }

    #[test]
    fn complete_rendered_frame_returns_every_lease() {
        let mut frame = FrameSequencer::new();
        frame.wait_frame().unwrap();
        frame.begin_frame().unwrap();
        frame.acquire_image().unwrap();
        frame.wait_image().unwrap();
        frame.submit_render().unwrap();
        frame.release_image().unwrap();
        frame.end_frame().unwrap();
        assert_eq!(frame.stage(), FrameStage::Idle);
    }

    #[test]
    fn non_rendered_frame_never_acquires_an_image() {
        let mut frame = FrameSequencer::new();
        frame.wait_frame().unwrap();
        frame.begin_frame().unwrap();
        frame.end_frame_without_image().unwrap();
        assert_eq!(frame.stage(), FrameStage::Idle);
    }

    #[test]
    fn release_before_wait_is_rejected_without_state_change() {
        let mut frame = FrameSequencer::new();
        frame.wait_frame().unwrap();
        frame.begin_frame().unwrap();
        frame.acquire_image().unwrap();

        let error = frame.release_image().unwrap_err();
        assert_eq!(error.expected, FrameStage::RenderSubmitted);
        assert_eq!(error.actual, FrameStage::ImageAcquired);
        assert_eq!(frame.stage(), FrameStage::ImageAcquired);
    }

    #[test]
    fn teardown_releases_local_sequence_state() {
        let mut frame = FrameSequencer::new();
        frame.wait_frame().unwrap();
        frame.begin_frame().unwrap();
        frame.acquire_image().unwrap();
        frame.reset_for_session_teardown();
        assert_eq!(frame.stage(), FrameStage::Idle);
    }
}
