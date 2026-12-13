// Empty plugin table, used when PRESS_PLUGINS_GEN_RS is not set (standalone
// builds and unit tests). `rho build` replaces this with a generated file.

#[no_mangle]
pub static press_plugins: [PressPluginDesc; 0] = [];

#[no_mangle]
pub static press_plugin_count: u32 = 0;
