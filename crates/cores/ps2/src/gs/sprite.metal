#include <metal_stdlib>
using namespace metal;
#pragma clang fp contract(off)

kernel void sprite(device uint *ram [[buffer(0)]],
                   device packed_uchar3 *rgb [[buffer(1)]],
                   constant uint *p [[buffer(2)]],
                   uint2 xy [[thread_position_in_grid]]) {
    uint w = p[0], h = p[1];
    if (xy.x >= w || xy.y >= h) return;
    uint stride = p[4], fx = p[5], fy = p[6], mask = p[7];
    device const uchar4 *src = (device const uchar4 *)ram + p[9];
    uint i = xy.y * stride + xy.x;
    uint4 left = uint4(src[i]) * (16-fy) + uint4(src[i+stride]) * fy;
    uint4 right = uint4(src[i+1]) * (16-fy) + uint4(src[i+stride+1]) * fy;
    uchar4 c = uchar4((left * (16-fx) + right * fx) >> 8);
    if (p[8]) c.a = 128;
    uint j = p[10] + xy.y * p[2] + xy.x;
    uint rgba = as_type<uint>(c);
    ram[j] = mask ? (ram[j] & mask) | (rgba & ~mask) : rgba;
    rgb[p[11] + xy.y*p[3] + xy.x] = packed_uchar3(c.rgb);
}

// One lane owns a destination pixel for the whole batch. Processing the
// triangles in GIF order preserves alpha and depth dependencies without atomics.
struct Vertex {
    int x, y;
    uint z;
    float s, t, q;
    uint color;
};
struct Triangle { Vertex a, b, c; uint area; };
inline int edge(Vertex a, Vertex b, int2 p) {
    int dx = b.x-a.x, dy = b.y-a.y;
    int e = dx*(p.y-a.y)-dy*(p.x-a.x);
    return e == 0 && !(dy < 0 || (dy == 0 && dx > 0)) ? -1 : e;
}

// PSMT8 full pages. Fetch CLUT colors before interpolation, including
// the GS exchange of index bits 3 and 4.
inline uint4 sampleColor(device const uchar4 *tex, device const uchar4 *palette,
                         uint x, uint y, uint stride, bool indexed) {
    if (!indexed) return uint4(tex[y*stride+x]);
    uint row = (y>>2)*2+(y&1);
    uint col = (x>>4)*8 + ((x&7)^(((y>>1 ^ y>>2)&1)<<2));
    uint offset = (row*(stride/2)+col)*4 + ((x>>3)&1)*2 + ((y>>1)&1);
    uint i = ((device const uchar *)tex)[offset];
    return uint4(palette[(i & ~24u) | ((i&8)<<1) | ((i&16)>>1)]);
}

constant bool indexed [[function_constant(0)]];

kernel void triangles(device uint *ram [[buffer(0)]],
                      device uint *depths [[buffer(1)]],
                      constant uint *p [[buffer(2)]],
                      device const uint2 *tiles [[buffer(4)]],
                      device const Triangle *tris [[buffer(3)]],
                      device packed_uchar3 *rgb [[buffer(5)]],
                      device atomic_uint *dirty [[buffer(6)]],
                      uint2 xy [[thread_position_in_grid]]) {
    if (xy.x >= p[0] || xy.y >= p[1]) return;
    uint2 mask = tiles[(xy.y/16)*((p[0]+31)/32)+xy.x/32];
    if (!any(mask != 0)) return;
    device const uchar4 *tex = (device const uchar4 *)ram + p[15];
    device const uchar4 *palette = (device const uchar4 *)ram + p[16];
    uint index = xy.y*p[19]+xy.x;
    uint z = depths[p[18]+index];
    int4 dst = int4(as_type<uchar4>(ram[p[17]+index]));
    int2 pos = int2(xy)*16 + int2(p[2],p[3]);

    bool touched = false;
    // Consume the low word first to preserve primitive order.
    uint bits = mask.x;
    uint base = 0;
    while (bits || mask.y) {
        if (!bits) {
            bits = mask.y;
            mask.y = 0;
            base = 32;
        }
        uint k = base + ctz(bits);
        bits &= bits-1;
        Triangle tri = tris[k];
        Vertex a=tri.a, b=tri.b, c=tri.c;
        int3 w = int3(edge(b,c,pos),edge(c,a,pos),edge(a,b,pos));
        if (any(w<0)) continue;
        // The CPU interpolates Z in double precision. All admitted sums
        // are exact integers, so integer division gives the same floor.
        ulong sum = ulong(w.x)*a.z + ulong(w.y)*b.z + ulong(w.z)*c.z;
        // Estimate with f32 then resolve the boundary in integer space.
        // Z <= 2^20, so the quotient error is less than one unit.
        uint z0 = uint(float(sum)/float(tri.area));
        ulong product = ulong(z0)*tri.area;
        uint depth = (z0 - uint(product>sum) + uint(product+tri.area<=sum)) & p[5];
        if (!indexed && depth < z) continue;
        touched = true;
        float3 stq = float(w.x)*float3(a.s,a.t,a.q)
                   + float(w.y)*float3(b.s,b.t,b.q)
                   + float(w.z)*float3(c.s,c.t,c.q);
        // A native reciprocal can cross a 12.4 texel boundary. Correct
        // the quotient using the residual before flooring the coordinates.
        float2 projected = stq.xy/stq.z;
        float2 residual = fma(-projected, float2(stq.z), stq.xy);
        projected += residual/stq.z;
        int2 uv = int2(floor(projected * float2(p[6],p[7]))) - 8;
        int2 lo = int2(p[8],p[9]), hi = int2(p[10],p[11]);
        int2 origin = int2(p[12],p[13]);
        uint2 l = uint2(clamp(uv>>4,lo,hi)-origin);
        uint2 r = uint2(clamp((uv>>4)+1,lo,hi)-origin);
        uint fx = uv.x & 15, fy = uv.y & 15;
        uint4 left = sampleColor(tex,palette,l.x,l.y,p[14],indexed)*(16-fy) + sampleColor(tex,palette,l.x,r.y,p[14],indexed)*fy;
        uint4 right = sampleColor(tex,palette,r.x,l.y,p[14],indexed)*(16-fy) + sampleColor(tex,palette,r.x,r.y,p[14],indexed)*fy;
        int4 src = int4((left*(16-fx)+right*fx)>>8);
        if (indexed) {
            uint4 color;
            if (a.color == b.color && b.color == c.color) {
                color = uint4(as_type<uchar4>(a.color));
            } else if (tri.area <= 0xffffffffu / 256u) {
                // Nonnegative weights sum to area. Even the correction
                // product (color + 1) * area fits in a 32-bit lane.
                uint4 numerator = uint(w.x)*uint4(as_type<uchar4>(a.color))
                                + uint(w.y)*uint4(as_type<uchar4>(b.color))
                                + uint(w.z)*uint4(as_type<uchar4>(c.color));
                color = uint4(float4(numerator)/float(tri.area));
                uint4 product = color*tri.area;
                color -= select(uint4(0),uint4(1),product>numerator);
                color += select(uint4(0),uint4(1),product+tri.area<=numerator);
            } else {
                ulong4 numerator = ulong(w.x)*ulong4(as_type<uchar4>(a.color))
                                 + ulong(w.y)*ulong4(as_type<uchar4>(b.color))
                                 + ulong(w.z)*ulong4(as_type<uchar4>(c.color));
                color = uint4(float4(numerator)/float(tri.area));
                ulong4 product = ulong4(color)*tri.area;
                color -= select(uint4(0),uint4(1),bool4(product>numerator));
                color += select(uint4(0),uint4(1),bool4(product+tri.area<=numerator));
            }
            src = min((src*int4(color))>>7,255);
        }
        if (src.a) {
            dst.rgb = clamp(dst.rgb + (((src.rgb-dst.rgb)*src.a)>>7),0,255);
            dst.a = src.a;
            if (!p[22]) z = depth;
        }
    }
    if (touched) {
        ram[p[17]+index] = as_type<uint>(uchar4(dst));
        depths[p[18]+index] = z;
        rgb[p[20]+xy.y*p[21]+xy.x] = packed_uchar3(uchar3(dst.rgb));
    }
    // A sprite always marks the field dirty. Standalone indexed batches
    // only count when at least one covered sample survives clipping.
    if (indexed && simd_any(touched) && simd_is_first())
        atomic_store_explicit(dirty, 1u, memory_order_relaxed);
}
