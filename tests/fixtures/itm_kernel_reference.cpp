// Independent bridge check generator: calls the bundled NTIA point_to_point
// entry directly, without itm_core.cpp or CXX. This checks wrapper transport;
// it is not a second-model scientific accuracy validation.
#include "../../cpp/ntia_itm.cpp"
#include <cstdio>

int main() {
    struct Case { const char* name; double eps, sigma, n; int climate, pol; double conf, rel; };
    const Case cases[] = {
        {"legacy", 15, .005, 301, 5, 1, .5, .5},
        {"sea_vertical", 80, 5, 320, 7, 1, .5, .5},
        {"sea_horizontal", 80, 5, 320, 7, 0, .5, .5},
        {"dry_vertical", 4, .001, 280, 4, 1, .5, .5},
        {"dry_horizontal", 4, .001, 280, 4, 0, .5, .5},
        {"confidence90", 15, .005, 301, 5, 1, .9, .5},
        {"reliability90", 15, .005, 301, 5, 1, .5, .9},
        {"both90", 15, .005, 301, 5, 1, .9, .9},
    };
    std::puts("case,loss_db,error");
    for (const auto& c : cases) {
        double pfl[103]; pfl[0] = 100; pfl[1] = 100;
        for (int i = 2; i < 103; ++i) pfl[i] = 100;
        double loss = 0; int error = 0; char mode[100] = {};
        point_to_point(pfl, 30, 2, c.eps, c.sigma, c.n, 900, c.climate, c.pol, c.conf, c.rel, loss, mode, error);
        std::printf("%s,%.17g,%d\n", c.name, loss, error);
    }
}
