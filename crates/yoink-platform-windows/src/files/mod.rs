//! Files and folders that cross to another PC (phase 5).

mod data_object;
mod descriptor;
mod walk;

pub use data_object::data_object;
pub use walk::find_files;
