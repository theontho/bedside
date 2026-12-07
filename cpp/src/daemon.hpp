#pragma once

#include "config.hpp"

namespace vitals {

int daemon_main(Config& cfg);
void install_signals();
bool daemon_stopping();

}  // namespace vitals
