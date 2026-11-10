// The FP16 capture converter (stage 4, Task 23; the spike's math, spike doc B4).
// Compiled at run time with D3DCompile from System32's d3dcompiler_47.dll.
//
// Input: an scRGB frame (linear BT.709, 1.0 = 80 nits) as R16G16B16A16_FLOAT.
// ps_bgra: SDR white mapped to 1.0, clamped, sRGB encoded, into B8G8R8A8.
// ps_y / ps_uv: BT.2020 PQ, BT.2020 non-constant-luminance Y'CbCr, 10-bit limited
// range in the high bits of P010's two planes (R16_UNORM luma, R16G16_UNORM chroma at
// half size, chroma as the 2x2 mean).

Texture2D<float4> src : register(t0);
cbuffer C : register(b0) { float sdr_scale; float white; float2 pad; };

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}

float srgb(float c) {
    c = saturate(c);
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}

float4 ps_bgra(float4 pos : SV_Position) : SV_Target {
    float3 c = src.Load(int3(pos.xy, 0)).rgb * sdr_scale;
    return float4(srgb(c.r), srgb(c.g), srgb(c.b), 1);
}

static const float3x3 to2020 = {
    0.627404, 0.329283, 0.043313,
    0.069097, 0.919540, 0.011362,
    0.016391, 0.088013, 0.895595 };

float3 pq(float3 nits) {
    float3 y = saturate(nits / 10000.0);
    float3 p = pow(y, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1 + 18.6875 * p), 78.84375);
}

float3 rgbpq(int2 p) {
    float3 c = max(src.Load(int3(p, 0)).rgb, 0);
    return pq(mul(to2020, c) * 80.0);
}

float luma(float3 e) { return dot(e, float3(0.2627, 0.6780, 0.0593)); }

float ps_y(float4 pos : SV_Position) : SV_Target {
    return (64.0 + 876.0 * luma(rgbpq(int2(pos.xy)))) * 64.0 / 65535.0;
}

float2 ps_uv(float4 pos : SV_Position) : SV_Target {
    int2 b = int2(pos.xy) * 2;
    float3 e = (rgbpq(b) + rgbpq(b + int2(1, 0)) + rgbpq(b + int2(0, 1)) + rgbpq(b + int2(1, 1))) * 0.25;
    float y = luma(e);
    float cb = (e.b - y) / 1.8814;
    float cr = (e.r - y) / 1.4746;
    return float2(512.0 + 896.0 * cb, 512.0 + 896.0 * cr) * 64.0 / 65535.0;
}
