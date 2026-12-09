//! [`Capture`] and [`Injector`] over each platform's backends (T-022 to T-025).
//!
//! The emulators are portable (generic over their sink), so their adaptation is
//! tested on Linux with the sinks that record; the captures only exist on their system.

#[cfg(any(windows, target_os = "macos"))]
use super::Capture;
use super::Injector;
use crate::event::InputEvent;
use crate::macos::emulate::{self as mac_emulate, MacEmulator, MacSink};
use crate::windows::emulate::{self as win_emulate, Emulator, InputSink};

impl<S: MacSink + Send> Injector for MacEmulator<S> {
    type Error = mac_emulate::EmulateError;

    fn inject(&mut self, event: &InputEvent) -> Result<(), Self::Error> {
        self.emit(event)
    }

    fn refresh(&mut self) -> Result<(), Self::Error> {
        MacEmulator::refresh(self)
    }
}

impl<S: InputSink + Send> Injector for Emulator<S> {
    type Error = win_emulate::EmulateError;

    fn inject(&mut self, event: &InputEvent) -> Result<(), Self::Error> {
        self.emulate(event)
    }

    fn refresh(&mut self) -> Result<(), Self::Error> {
        self.refresh_desktop()
    }

    fn set_focus(&mut self, here: bool) -> Result<(), Self::Error> {
        Emulator::set_focus(self, here)
    }

    fn tick(&mut self) -> Result<(), Self::Error> {
        self.watch()
    }
}

#[cfg(target_os = "macos")]
impl Capture for crate::macos::capture::MacCapture {
    type Error = crate::macos::capture::CaptureError;

    fn set_grab(&mut self, grab: bool) -> Result<(), Self::Error> {
        crate::macos::capture::MacCapture::set_grab(self, grab)
    }

    fn warp(&mut self, pos: crate::geometry::Point) -> Result<(), Self::Error> {
        crate::macos::capture::MacCapture::warp(self, pos)
    }
}

#[cfg(windows)]
impl Capture for crate::windows::capture::WindowsCapture {
    type Error = crate::windows::capture::CaptureError;

    fn set_grab(&mut self, grab: bool) -> Result<(), Self::Error> {
        crate::windows::capture::WindowsCapture::set_grab(self, grab);
        Ok(())
    }

    fn warp(&mut self, pos: crate::geometry::Point) -> Result<(), Self::Error> {
        crate::windows::capture::WindowsCapture::warp(self, pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{HidUsage, KeyState};
    use crate::macos::emulate::RecordingSink;

    #[test]
    fn the_mac_emulator_injects_as_injector() {
        let mut e = MacEmulator::new(RecordingSink::new()).unwrap();
        let key = InputEvent::Key {
            usage: HidUsage::key(0x04),
            state: KeyState::Pressed,
        };
        Injector::inject(&mut e, &key).unwrap();
        assert_eq!(e.sink_mut().take().len(), 1);
        Injector::refresh(&mut e).unwrap();
    }
}
