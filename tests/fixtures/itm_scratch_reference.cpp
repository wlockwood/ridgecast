// Frozen allocation-era bridge/statistic from Git07f50f37. Test linkage only.
#include "itm_core.h"
#include <vector>
#include <cmath>
#include <limits>
#if defined(_WIN32)
#define ItmCall __stdcall
#else
#define ItmCall
#endif
void ItmCall point_to_point(double[],double,double,double,double,double,double,int,int,double,double,double&,char*,int&);
int mymin(const int&,const int&);
int mymax(const int&,const int&);
void z1sq1(double[],const double&,const double&,double&,double&);
double qtile(const int&,double[],const int&);
double d1thx(double[],const double&,const double&);
namespace scratch_reference {
using itm::ProfileResult;
using itm::ItmInputs;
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

    std::vector<double> elev;
    elev.resize(profile.size() + 2);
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

double d1thx(double pfl[], const double &x1, const double &x2)
{ int np, ka, kb, n, k, j;
  double d1thxv, sn, xa, xb;

  np=(int)pfl[0];
  xa=x1/pfl[1];
  xb=x2/pfl[1];
  d1thxv=0.0;
  if(xb-xa<2.0)
    return d1thxv;
  ka=(int)(0.1*(xb-xa+8.0));
  ka=mymin(mymax(4,ka),25);
  n=10*ka-5;
  kb=n-ka+1;
  sn=n-1;
  std::vector<double> s(n+2);
  s[0]=sn;
  s[1]=1.0;
  xb=(xb-xa)/sn;
  k=(int)(xa+1.0);
  xa-=(double)k;
  for(j=0;j<n;j++)
    { while(xa>0.0 && k<np)
	    { xa-=1.0;
		  ++k;
		}
	  s[j+2]=pfl[k+2]+(pfl[k+2]-pfl[k+1])*xa;
	  xa=xa+xb;
	}
  z1sq1(s.data(),0.0,sn,xa,xb);
  xb=(xb-xa)/sn;
  for(j=0;j<n;j++)
    { s[j+2]-=xa;
	  xa=xa+xb;
	}
  d1thxv=qtile(n-1,s.data()+2,ka-1)-qtile(n-1,s.data()+2,kb-1);
  d1thxv/=1.0-0.8*exp(-(x2-x1)/50.0e3);
  return d1thxv;
}

}
extern "C" void ridgecast_itm_reference(const double* profile,size_t count,const double* args,double* out) {
    itm::ItmInputs settings{args[4],args[5],args[6],static_cast<int>(args[7]),static_cast<int>(args[8]),args[9],args[10]};
    auto result=scratch_reference::calculate_path_loss_configured(args[0],args[1],args[2],args[3],rust::Slice<const double>(profile,count),settings);
    out[0]=result.path_loss_db;out[1]=result.confidence;
}
extern "C" void ridgecast_itm_statistics(double* pfl,double x1,double x2,double* out) {
    out[0]=scratch_reference::d1thx(pfl,x1,x2);
    out[1]=d1thx(pfl,x1,x2);
}
