//! Files and folders that cross to another PC (phase 5).

mod data_object;
mod descriptor;
mod drop_list;

pub use data_object::{data_object, drag_object};
pub use drop_list::{drop_list, dropped_paths};
