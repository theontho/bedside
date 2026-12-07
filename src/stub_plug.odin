// Placeholder (replaced by plug.odin).
package vitals

Plug :: struct {}

plug_init :: proc(p: ^Plug, cfg: Plug_Config, reg: ^Registry) -> bool { return false }
plug_sample :: proc(p: ^Plug, s: ^Sample) {}
plug_destroy :: proc(p: ^Plug) {}
