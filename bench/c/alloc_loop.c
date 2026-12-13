/* C reference: 10^5 allocations of a 64-double block, freed each round.
   Matches bench/fixtures/alloc_loop.pressl. */
#include <stdlib.h>
int main(void) {
    volatile long n = 100000;
    volatile double acc = 0;
    for (long i = n; i > 0; i--) {
        double *a = (double *)calloc(64, sizeof(double));
        if (!a) return 1;
        acc += 64.0; /* len(a) == 64 */
        free(a);
    }
    long out = (long)acc;
    return (int)(out & 0xFFFFFFFF);
}
