//! Режим Win+4: прокрутка колесом по вертикальному отклонению курсора от якоря.
//! Внутри круга — мёртвая зона; дальше скорость растёт линейно с расстоянием.

use std::time::Duration;

use x11rb::protocol::xproto::{ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use crate::mouse::Mouse;
use crate::overlay::{Overlay, RADIUS};

pub const TICK: Duration = Duration::from_millis(20);
const DEADZONE_PX: f64 = RADIUS as f64 + 2.0;
const CLICKS_PER_SEC_PER_PX: f64 = 0.25;
const MAX_CLICKS_PER_SEC: f64 = 60.0;

#[derive(Default)]
pub struct ScrollState {
	active: bool,
	key_down: bool,
	anchor_y: i16,
	acc: f64,
}

impl ScrollState {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn is_active(&self) -> bool {
		self.active
	}

	/// Нажатие Win+4 переключает режим. Дубликаты из двух каналов
	/// (XGrabKey + XI2 raw) гасятся флагом key_down.
	pub fn on_press(&mut self, conn: &RustConnection, root: Window, overlay: &mut Overlay) {
		if self.key_down {
			return;
		}
		self.key_down = true;
		if self.active {
			self.stop(overlay);
			return;
		}
		if let Some(p) = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()) {
			self.anchor_y = p.root_y;
			self.acc = 0.0;
			self.active = true;
			overlay.show(p.root_x, p.root_y);
		}
	}

	pub fn on_release(&mut self) {
		self.key_down = false;
	}

	pub fn stop(&mut self, overlay: &mut Overlay) {
		self.active = false;
		overlay.hide();
	}

	/// Шаг таймера: эмитим накопленные дробные «щелчки» колеса.
	pub fn tick(&mut self, conn: &RustConnection, root: Window, mouse: &Mouse) {
		if !self.active {
			return;
		}
		let Some(p) = conn.query_pointer(root).ok().and_then(|c| c.reply().ok()) else {
			return;
		};
		let dy = p.root_y - self.anchor_y;
		let speed = ((dy.unsigned_abs() as f64 - DEADZONE_PX).max(0.0) * CLICKS_PER_SEC_PER_PX)
			.min(MAX_CLICKS_PER_SEC);
		self.acc += speed * TICK.as_secs_f64();
		while self.acc >= 1.0 {
			mouse.wheel(dy < 0);
			self.acc -= 1.0;
		}
	}
}
