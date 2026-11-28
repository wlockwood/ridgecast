#pragma once
#include "rust/cxx.h"
#include <cstdint>
namespace ridgecast_p1812 {
struct Inputs;
struct Mechanisms;
double calculate(const Inputs&, rust::Slice<const double>, rust::Slice<const double>, rust::Slice<const double>, rust::Slice<const std::int32_t>);
Mechanisms mechanisms(const Inputs&, rust::Slice<const double>, rust::Slice<const double>, rust::Slice<const double>, rust::Slice<const std::int32_t>);
}
