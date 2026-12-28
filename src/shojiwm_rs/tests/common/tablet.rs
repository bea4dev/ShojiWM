//! A graphics tablet's pen for driving the compositor's input path from a test.

use smithay::backend::input::{
    AbsolutePositionEvent, Device, DeviceCapability, Event, InputBackend, ProximityState,
    TabletToolAxisEvent, TabletToolCapabilities, TabletToolDescriptor, TabletToolEvent,
    TabletToolProximityEvent, TabletToolType, UnusedEvent,
};

#[derive(Debug)]
pub struct Tablet;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TabletDevice;

impl Device for TabletDevice {
    fn id(&self) -> String {
        "test-tablet".into()
    }

    fn name(&self) -> String {
        "test tablet".into()
    }

    fn has_capability(&self, capability: DeviceCapability) -> bool {
        capability == DeviceCapability::TabletTool
    }

    fn usb_id(&self) -> Option<(u32, u32)> {
        None
    }

    fn syspath(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// The pen at a position given as a fraction of the tablet's surface. As a
/// proximity event it is the pen coming into range.
pub struct Pen {
    pub time: u64,
    pub x: f64,
    pub y: f64,
}

impl Event<Tablet> for Pen {
    fn time(&self) -> u64 {
        self.time
    }

    fn device(&self) -> TabletDevice {
        TabletDevice
    }
}

impl AbsolutePositionEvent<Tablet> for Pen {
    fn x(&self) -> f64 {
        self.x
    }

    fn y(&self) -> f64 {
        self.y
    }

    fn x_transformed(&self, width: i32) -> f64 {
        self.x * f64::from(width)
    }

    fn y_transformed(&self, height: i32) -> f64 {
        self.y * f64::from(height)
    }
}

impl TabletToolEvent<Tablet> for Pen {
    fn tool(&self) -> TabletToolDescriptor {
        TabletToolDescriptor {
            tool_type: TabletToolType::Pen,
            hardware_serial: 1,
            hardware_id_wacom: 0,
            capabilities: TabletToolCapabilities::empty(),
        }
    }

    fn delta_x(&self) -> f64 {
        0.0
    }

    fn delta_y(&self) -> f64 {
        0.0
    }

    fn distance(&self) -> f64 {
        0.0
    }

    fn distance_has_changed(&self) -> bool {
        false
    }

    fn pressure(&self) -> f64 {
        0.0
    }

    fn pressure_has_changed(&self) -> bool {
        false
    }

    fn slider_position(&self) -> f64 {
        0.0
    }

    fn slider_has_changed(&self) -> bool {
        false
    }

    fn tilt_x(&self) -> f64 {
        0.0
    }

    fn tilt_x_has_changed(&self) -> bool {
        false
    }

    fn tilt_y(&self) -> f64 {
        0.0
    }

    fn tilt_y_has_changed(&self) -> bool {
        false
    }

    fn rotation(&self) -> f64 {
        0.0
    }

    fn rotation_has_changed(&self) -> bool {
        false
    }

    fn wheel_delta(&self) -> f64 {
        0.0
    }

    fn wheel_delta_discrete(&self) -> i32 {
        0
    }

    fn wheel_has_changed(&self) -> bool {
        false
    }
}

impl TabletToolAxisEvent<Tablet> for Pen {}

impl TabletToolProximityEvent<Tablet> for Pen {
    fn state(&self) -> ProximityState {
        ProximityState::In
    }
}

impl InputBackend for Tablet {
    type Device = TabletDevice;
    type KeyboardKeyEvent = UnusedEvent;
    type PointerAxisEvent = UnusedEvent;
    type PointerButtonEvent = UnusedEvent;
    type PointerMotionEvent = UnusedEvent;
    type PointerMotionAbsoluteEvent = UnusedEvent;
    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;
    type TouchDownEvent = UnusedEvent;
    type TouchUpEvent = UnusedEvent;
    type TouchMotionEvent = UnusedEvent;
    type TouchCancelEvent = UnusedEvent;
    type TouchFrameEvent = UnusedEvent;
    type TabletToolAxisEvent = Pen;
    type TabletToolProximityEvent = Pen;
    type TabletToolTipEvent = UnusedEvent;
    type TabletToolButtonEvent = UnusedEvent;
    type SwitchToggleEvent = UnusedEvent;
    type SpecialEvent = ();
}
