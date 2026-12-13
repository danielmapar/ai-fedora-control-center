pub mod claude_desktop;
pub mod desktop;
pub mod dnf;
pub mod drivers;

pub use claude_desktop::task_claude_desktop;
pub use desktop::{task_flatpak_system, task_flatpak_user, task_gnome_extensions};
pub use dnf::{task_dnf_upgrade, task_needs_restarting};
pub use drivers::{task_akmods_nvidia, task_displaylink_evdi, task_fwupd};
