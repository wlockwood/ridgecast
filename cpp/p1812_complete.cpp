#include "ridgecast/src/engine/p1812_complete.rs.h"
#include "ITURP_1812.h"
#include "ITURP_2001.h"
#include <cmath>
#include <limits>
#include <vector>
namespace ridgecast_p1812 {
// Independent reference tests inspect each standard mechanism rather than
// letting compensating intermediate errors hide behind the final loss.
class MechanismProbe : public ITURP_1812 {
public:
    Mechanisms run(const Inputs& in, std::vector<double>& d, std::vector<double>& h,
                   std::vector<double>& clutter, std::vector<RadioClimaticZone>& zones) {
        SetPredictionResolution(in.prediction_resolution_m);
        const auto n = static_cast<unsigned int>(h.size());
        std::vector<double> g, sections;
        double R, dtm, dlm, latitude, longitude, ae, ab;
        _gProfile(n, h.data(), nullptr, clutter.data(), nullptr, g, R);
        _LengthOfPathSectionsProfile(n, d.data(), sections);
        ITURP_2001::GreatCircleIntermediatePoint(in.tx_lat, in.tx_lon, in.rx_lat, in.rx_lon, d.back()/2, latitude, longitude);
        _LongestContinuousLand(d.back(), n, zones.data(), sections.data(), dtm, dlm);
        Mechanisms result{};
        result.beta0 = _B0(latitude, dtm, dlm);
        _EffectiveEarthRadius(in.delta_n, ae, ab);
        result.water_fraction = _OverWaterPercent(d.back(), n, zones.data(), sections.data());
        const double dct = std::isfinite(in.coast_tx_km) ? in.coast_tx_km : _Dct(n, zones.data(), sections.data());
        const double dcr = std::isfinite(in.coast_rx_km) ? in.coast_rx_km : _Dcr(n, zones.data(), sections.data());
        double dlt, dlr, thetat, thetar, theta, hstd, hsrd, hte, hre, hm, losbeta;
        _PathProfileParameters(in.frequency_ghz, in.tx_height_agl_m, in.rx_height_agl_m, n, d.data(), h.data(), ae, dlt, dlr, thetat, thetar, theta, hstd, hsrd, hte, hre, hm);
        const double hts = h.front()+in.tx_height_agl_m, hrs = h.back()+in.rx_height_agl_m;
        _LoSPropagationLoss(in.frequency_ghz, in.time_percent, result.beta0, hts, hrs, d.back(), dlt, dlr, result.free_space_db, result.los_db, losbeta);
        _DiffractionLoss(in.frequency_ghz, in.time_percent, result.beta0, hts, hrs, in.vertical, ae, ab, n, d.data(), g.data(), result.water_fraction, hstd, hsrd, result.free_space_db, result.los_db, result.diffraction_loss_db, result.diffraction_median_loss_db, result.diffraction_db);
        result.troposcatter_db = _TroposcatterLoss(in.frequency_ghz, in.time_percent, d.back(), theta, in.n0);
        result.ducting_db = _DuctingLayerReflectionLoss(in.frequency_ghz, in.time_percent, ae, result.beta0, dlm, d.back(), hts, hrs, dlt, dlr, thetat, thetar, hte, hre, hm, result.water_fraction, dct, dcr);
        result.combined_db = _50PLocBasicTransmissionLoss(in.time_percent, result.beta0, d.back(), theta, result.water_fraction, result.los_db, losbeta, result.diffraction_loss_db, result.diffraction_median_loss_db, result.ducting_db, result.diffraction_db, result.troposcatter_db);
        return result;
    }
};
Mechanisms mechanisms(const Inputs& in, rust::Slice<const double> distances,
                      rust::Slice<const double> ground, rust::Slice<const double> clutter,
                      rust::Slice<const std::int32_t> zones) {
    if (ground.size() < 3 || distances.size() != ground.size() || clutter.size() != ground.size() || zones.size() != ground.size()) return {};
    std::vector<double> d(distances.begin(), distances.end()), h(ground.begin(), ground.end()), r(clutter.begin(), clutter.end());
    std::vector<ITURP_1812::RadioClimaticZone> z;
    for (const auto code : zones) z.push_back(static_cast<ITURP_1812::RadioClimaticZone>(code));
    MechanismProbe model;
    return model.run(in, d, h, r, z);
}
double calculate(const Inputs& in, rust::Slice<const double> distances,
                 rust::Slice<const double> ground, rust::Slice<const double> clutter,
                 rust::Slice<const std::int32_t> zones) {
    try {
        if (ground.size() < 3 || distances.size() != ground.size() || clutter.size() != ground.size() || zones.size() != ground.size())
            return std::numeric_limits<double>::quiet_NaN();
        std::vector<double> d(distances.begin(), distances.end());
        std::vector<double> h(ground.begin(), ground.end());
        std::vector<double> r(clutter.begin(), clutter.end());
        std::vector<ITURP_1812::RadioClimaticZone> z;
        z.reserve(zones.size());
        for (const auto code : zones) z.push_back(static_cast<ITURP_1812::RadioClimaticZone>(code));
        ITURP_1812 model;
        model.SetPredictionResolution(in.prediction_resolution_m);
        return model.BasicTransmissionloss(in.frequency_ghz, in.time_percent, in.location_percent,
            in.tx_lat, in.tx_lon, in.rx_lat, in.rx_lon, in.tx_height_agl_m, in.rx_height_agl_m,
            in.vertical, static_cast<unsigned int>(h.size()), d.data(), h.data(), nullptr, r.data(), nullptr,
            z.data(), std::isfinite(in.coast_tx_km) ? in.coast_tx_km : ITURP_1812::AUTO,
            std::isfinite(in.coast_rx_km) ? in.coast_rx_km : ITURP_1812::AUTO, in.delta_n, in.n0);
    } catch (...) { return std::numeric_limits<double>::quiet_NaN(); }
}
}
