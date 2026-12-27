// SPDX-License-Identifier: MIT
#include <algorithm>
#include <cassert>
#include <cstdio>
using std::max;
using std::min;
#include "../helpers/ruxn_resolve.metal"

template<class T> struct image {
    unsigned count;
    T values[8];

    T read(unsigned pixel, unsigned sample) const {
        assert(pixel == 31 && sample < count);
        return values[sample];
    }
    unsigned get_num_samples() const { return count; }
};

int main() {
    for (unsigned count : {2, 4, 8}) {
        image<float> color{count, {4, 3, 5, 1, 6, 2, 0, 7}};
        image<int> signed_value{count, {-7, 5, -12, 6, -8, 120, -30, 2}};
        image<unsigned> stencil{count, {255, 0, 1, 13, 16, 32, 63, 21}};
        float sum = 0;
        for (unsigned i = 0; i < count; ++i) {
            assert(resolve_samples(color, 31, 0, i) == color.values[i]);
            assert(resolve_samples(stencil, 31, 0, i) == stencil.values[i]);
            sum += color.values[i];
        }
        assert(resolve_samples(color, 31, 3, 0) == sum / count);
        assert(resolve_samples(stencil, 31, 1, 0) == 0);
        assert(resolve_samples(stencil, 31, 2, 0) == 255);
        auto bounds = std::minmax_element(signed_value.values, signed_value.values + count);
        assert(resolve_samples(signed_value, 31, 1, 0) == *bounds.first);
        assert(resolve_samples(signed_value, 31, 2, 0) == *bounds.second);
        std::printf("%ux sample copy, min, max and average passed\n", count);
    }
}
