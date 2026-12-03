//! Состояние кнопок: клавиша Win+N зеркально управляет кнопкой мыши.
//!
//! - быстрый тап (нажал-отпустил) → одиночный клик;
//! - два быстрых тапа подряд     → двойной клик (приложение само распознаёт
//!   два близких клика, как от настоящей мыши);
//! - удержание                   → кнопка мыши зажата до отпускания клавиши.
//!
//! Дубликаты событий из двух каналов (XGrabKey + XI2 raw) гасятся флагом down.

use crate::mouse::{Button, Mouse};

struct ButtonState {
	button: Button,
	down: bool,
}

impl ButtonState {
	const fn new(button: Button) -> Self {
		Self {
			button,
			down: false,
		}
	}

	fn on_key_press(&mut self, mouse: &Mouse) {
		// Повторные KeyPress от автоповтора игнорируем.
		if !self.down {
			mouse.press(self.button);
			self.down = true;
		}
	}

	fn on_key_release(&mut self, mouse: &Mouse) {
		// Отпускание шлём безусловно: дубликаты из двух каналов безвредны,
		// зато кнопка на сервере гарантированно поднимается и не залипает.
		mouse.release(self.button);
		self.down = false;
	}
}

pub struct Logic {
	states: [ButtonState; 3],
}

impl Logic {
	pub fn new() -> Self {
		Self {
			states: [
				ButtonState::new(Button::Left),
				ButtonState::new(Button::Middle),
				ButtonState::new(Button::Right),
			],
		}
	}

	fn state(&mut self, button: Button) -> &mut ButtonState {
		&mut self.states[button.code() as usize - 1]
	}

	pub fn on_key_press(&mut self, button: Button, mouse: &Mouse) {
		self.state(button).on_key_press(mouse);
	}

	pub fn on_key_release(&mut self, button: Button, mouse: &Mouse) {
		self.state(button).on_key_release(mouse);
	}

	/// Отпустить всё при выходе, чтобы кнопка не осталась зажатой.
	pub fn release_all(&mut self, mouse: &Mouse) {
		for state in &mut self.states {
			state.on_key_release(mouse);
		}
	}
}
