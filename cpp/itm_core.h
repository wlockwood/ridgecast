#pragma once

#include "rust/cxx.h"
#include "ridgecast/src/engine/itm.rs.h"

namespace itm {

ProfileResult calculate_path_loss(double freq_mhz, double tx_height_m, double rx_height_m, double step_m, rust::Slice<const double> profile);
ProfileResult calculate_path_loss_configured(double freq_mhz, double tx_height_m, double rx_height_m, double step_m, rust::Slice<const double> profile, const ItmInputs& inputs);

} // namespace itm
