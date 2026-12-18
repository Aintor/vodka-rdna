// What the backend's objects name of DLSSNR-AMD's in-game menu, which is not linked: the caller has its own.
#include "nr_pe_control.hpp"
#include "nr_pe_menu.hpp"

namespace nr::pe::control {
void report(const Status&) {}
void layer_reuse_failed(int, const char*) {}
}
namespace nr::pe::menu {
void install() {}
}
