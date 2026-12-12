//! bedside-collect: the samplers. CPU, memory, disks, network, GPUs and
//! power (`collect`), sensors, processes (`procs`), per-app energy, whole
//! machine power from the recorded series (`energy`), smart plugs, and the
//! optional macOS root helper.
pub mod appenergy;
pub mod collect;
pub mod energy;
pub mod macos_helper;
pub mod plug;
pub mod procs;
pub mod rusage;
pub mod sensors;

// the lower crates, under the paths these modules have always used
#[cfg(test)]
use bedside_core::codec;
#[cfg(target_os = "linux")]
use bedside_core::elog;
#[cfg(windows)]
use bedside_core::win;
use bedside_core::{series, sys};
use bedside_proto as proto;
