#include <stdio.h>
#include "Common.h"
#include "Noise.h"
int main(void) {
    struct NoiseParams noise = {0};
    if (AllocateNoiseMemory(&noise) != RTN_ALLOCATEP372OK) return 1;
    const int months[] = {1, 4, 7, 10};
    const double locations[][2] = {{40, 165}, {47, -122}, {-34, 151}, {0, 0}};
    for (int m=0; m<4; ++m) {
        if (ReadFamDud(&noise, ".feature-work/scientific-sources/", months[m]-1) != RTN_READFAMDUDOK) return 2;
        for (int loc=0; loc<4; ++loc) for (int hour=0; hour<=12; hour+=12) {
            AtmosphericNoise(&noise, hour, locations[loc][1]*D2R, locations[loc][0]*D2R, 25);
            printf("%d,%d,%.0f,%.0f,25,%.15g,%.15g,%.15g\n",months[m],hour,locations[loc][0],locations[loc][1],noise.FaA,noise.DuA,noise.DlA);
        }
    }
    if (ReadFamDud(&noise, ".feature-work/scientific-sources/", 0) != RTN_READFAMDUDOK) return 2;
    for (int loc=0; loc<4; ++loc) for (int f=20; f<=30; f+=10) {
        AtmosphericNoise(&noise, 6, locations[loc][1]*D2R, locations[loc][0]*D2R, f);
        printf("1,6,%.0f,%.0f,%d,%.15g,%.15g,%.15g\n",locations[loc][0],locations[loc][1],f,noise.FaA,noise.DuA,noise.DlA);
    }
    AtmosphericNoise(&noise, 14, 165*D2R, 40*D2R, 1);
    printf("1,14,40,165,1,%.15g,%.15g,%.15g\n",noise.FaA,noise.DuA,noise.DlA);
    FreeNoiseMemory(&noise);
    return 0;
}
