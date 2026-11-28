#include "itm_core.h"
#include "itm_scratch.h"
#include <memory>
#include <utility>
#include <cmath>
#include <limits>

#if defined(_WIN32)
#define ItmCall __stdcall
#else
#define ItmCall
#endif

void ItmCall point_to_point(double elev[], double tht_m, double rht_m,
          double eps_dielect, double sgm_conductivity, double eno_ns_surfref,
		  double frq_mhz, int radio_climate, int pol, double conf, double rel,
		  double &dbloss, char *strmode, int &errnum);


namespace {
// Bound retained high-water storage to 2 MiB per calling thread. Larger valid
// profiles and nested borrows use independent, nonretained exact-sized arrays.
constexpr size_t retained_doubles=262144;
struct Workspace {
    std::unique_ptr<double[]> values;
    size_t capacity=0;
    bool borrowed=false;
};
thread_local Workspace workspace;
class ProfileScratch {
    std::unique_ptr<double[]> local;
    double* values=nullptr;
    bool borrowed=false;
public:
    explicit ProfileScratch(size_t needed) {
        if (!workspace.borrowed && needed<=retained_doubles) {
            if (workspace.capacity<needed) {
                size_t capacity=256;
                while (capacity<needed) capacity*=2;
                // Deliberately uninitialized; every live value is assigned by
                // the unchanged bridge layout before the model reads it.
                std::unique_ptr<double[]> replacement(new double[capacity]);
                itm_scratch::allocated();
                workspace.values=std::move(replacement);
                workspace.capacity=capacity;
            }
            workspace.borrowed=true;
            borrowed=true;
            values=workspace.values.get();
        } else {
            local.reset(new double[needed]);
            itm_scratch::allocated();
            values=local.get();
        }
    }
    ~ProfileScratch(){if(borrowed)workspace.borrowed=false;}
    ProfileScratch(const ProfileScratch&)=delete;
    ProfileScratch& operator=(const ProfileScratch&)=delete;
    double* data(){return values;}
    double& operator[](size_t index){return values[index];}
};
}

namespace itm {

ProfileResult calculate_path_loss(double freq_mhz, double tx_height_m, double rx_height_m, double step_m, rust::Slice<const double> profile) {
    ItmInputs inputs{15.0, 0.005, 301.0, 5, 1, 0.5, 0.5};
    return calculate_path_loss_configured(freq_mhz, tx_height_m, rx_height_m, step_m, profile, inputs);
}

ProfileResult calculate_path_loss_configured(double freq_mhz, double tx_height_m, double rx_height_m, double step_m, rust::Slice<const double> profile, const ItmInputs& inputs) {
    ProfileResult result;
    result.path_loss_db = std::numeric_limits<double>::quiet_NaN();
    result.confidence = 0.0;
    
    if (profile.size() < 2 || profile.size() > 1000000
        || !std::isfinite(freq_mhz) || freq_mhz < 20.0 || freq_mhz > 20000.0
        || !std::isfinite(tx_height_m) || tx_height_m <= 0.0
        || !std::isfinite(rx_height_m) || rx_height_m <= 0.0
        || !std::isfinite(step_m) || step_m <= 0.0
        || !std::isfinite(inputs.dielectric_constant) || inputs.dielectric_constant <= 1.0
        || !std::isfinite(inputs.conductivity_s_per_m) || inputs.conductivity_s_per_m <= 0.0
        || !(inputs.surface_refractivity_n >= 250.0 && inputs.surface_refractivity_n <= 400.0)
        || inputs.climate < 1 || inputs.climate > 7
        || inputs.polarization < 0 || inputs.polarization > 1
        || !(inputs.confidence >= 0.01 && inputs.confidence <= 0.99)
        || !(inputs.reliability >= 0.01 && inputs.reliability <= 0.99)) {
        return result;
    }

    ProfileScratch elev(profile.size() + 2);
    elev[0] = profile.size() - 1;
    elev[1] = step_m; // Distance between points in meters
    for (size_t i = 0; i < profile.size(); ++i) {
        if (!std::isfinite(profile[i])) return result;
        elev[i + 2] = profile[i];
    }

    double dbloss = 0.0;
    char strmode[100] = {0};
    int errnum = 0;

    point_to_point(elev.data(), tx_height_m, rx_height_m,
        inputs.dielectric_constant, inputs.conductivity_s_per_m, inputs.surface_refractivity_n,
        freq_mhz, inputs.climate, inputs.polarization,
        inputs.confidence, inputs.reliability,
        dbloss, strmode, errnum);

    result.path_loss_db = dbloss;
    
    // Convert error codes to a rough confidence metric
    if (errnum == 0) {
        result.confidence = 1.0;
    } else if (errnum == 1 || errnum == 2) {
        result.confidence = 0.8;
    } else if (errnum == 3) {
        result.confidence = 0.4;
    } else {
        result.confidence = 0.1;
    }

    return result;
}

} // namespace itm

namespace itm_scratch {
#ifdef RIDGECAST_ITM_DEBUG_INSTRUMENT
thread_local std::uint64_t count=0;
void allocated(){++count;}
#else
void allocated(){}
#endif
}
extern "C" std::uint64_t ridgecast_itm_scratch_allocations(){
#ifdef RIDGECAST_ITM_DEBUG_INSTRUMENT
return itm_scratch::count;
#else
return 0;
#endif
}
extern "C" void ridgecast_itm_scratch_reset(){
#ifdef RIDGECAST_ITM_DEBUG_INSTRUMENT
itm_scratch::count=0;
#endif
}

extern "C" size_t ridgecast_itm_retained_scratch_bytes(){return workspace.capacity*sizeof(double);}
extern "C" bool ridgecast_itm_scratch_reentrant_probe(){
    {
        ProfileScratch outer(1024);
        for(size_t i=0;i<1024;++i)outer[i]=17.0+static_cast<double>(i);
        {
            ProfileScratch nested(1024);
            if(nested.data()==outer.data())return false;
            for(size_t i=0;i<1024;++i)nested[i]=-static_cast<double>(i);
        }
        double invalid[]={100.0,std::numeric_limits<double>::quiet_NaN(),100.0};
        itm::ItmInputs inputs{15.0,0.005,301.0,5,1,0.5,0.5};
        auto rejected=itm::calculate_path_loss_configured(900.0,30.0,2.0,100.0,rust::Slice<const double>(invalid,3),inputs);
        if(!std::isnan(rejected.path_loss_db)||rejected.confidence!=0.0)return false;
        for(size_t i=0;i<1024;++i)if(outer[i]!=17.0+static_cast<double>(i))return false;
        if(!workspace.borrowed)return false;
    }
    return !workspace.borrowed;
}
