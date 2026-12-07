// STUB: replaced by the TUI implementation.
#include "tui.hpp"

namespace vitals {
int tui_main(Config&, const std::optional<std::string>&, const TuiOpts&) {
    eprint("vitals: TUI not implemented yet\n");
    return 1;
}
}  // namespace vitals
