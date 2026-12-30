use chad::winit::event::MouseScrollDelta;
use std::time::Instant;

#[derive(Default)]
pub(super) struct WheelDecoder(chad::WheelDecoder);
impl WheelDecoder {
    pub fn decode(&mut self, delta: &MouseScrollDelta, scale: f32, shift: bool, now: Instant) -> (f32, bool, bool) {
        let (x, y, precision) = self.0.decode(delta, scale, scale, now);
        let horizontal = x.abs() > y.abs();
        (if horizontal { x } else { y }, horizontal || shift, precision)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/desktop/scroll.rs"]
mod tests;
