use std::mem;

use crossterm::event::KeyEvent;

use crate::tui::widgets::select::{self, Menu};

use super::*;

mod forms;
mod list;
mod panel;
mod threads;

impl App {
    pub(in crate::tui) fn dismiss_keys(&mut self) {
        if let Foreground::Keys(behind) = mem::take(&mut self.foreground) {
            self.foreground = *behind;
        }
    }

    fn open_menu(&mut self) -> Option<&mut dyn Menu> {
        match self.foreground {
            Foreground::Tasks => {
                select::opened([&mut self.task_filter as &mut dyn Menu, &mut self.task_sort])
            }
            _ => None,
        }
    }

    pub(in crate::tui) fn menu_key(&mut self, key: KeyEvent) -> bool {
        let Some(menu) = self.open_menu() else {
            return false;
        };
        menu.key(key);
        // The list a menu filters is rebuilt under the cursor, which is found again
        // by what it was on rather than by where it was.
        match self.foreground {
            Foreground::Tasks => self.apply_task_view(),
            Foreground::Threads => self.apply_thread_view(),
            _ => {}
        }
        true
    }
}
