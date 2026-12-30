// The desktop image (BGRA) to NV12, in two draws: brightness (Y), then colour (UV).
// With the mouse pointer: the same two draws again, only for the small area of the pointer.
// The program contains the compiled files. After a change here run `src/shaders/compile.ps1`.

Texture2D<float4> desk : register(t0);
Texture2D<float4> pointer_tex : register(t1); // colour already multiplied with alpha
SamplerState soft : register(s0);
SamplerState soft_edge : register(s1); // see-through outside of the picture

cbuffer Area : register(b0) {
    float4 place;  // the pointer in the picture: left, top, right, bottom, each 0 to 1
    float4 corner; // the same corners in the pointer texture
    float2 taps;   // the distance of the four samples from the middle, for a smaller picture. 0 = one sample.
    float turn;    // the screen stands: 0 = no, 1 to 3 = turned by 90, 180 or 270 degrees
};

struct V {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
    float2 puv : TEXCOORD1;
};

// Windows gives the image of a turned screen as the panel shows it. This is the place in that image.
float2 on_panel(float2 p) {
    if (turn == 1) return float2(p.y, 1 - p.x);
    if (turn == 2) return 1 - p;
    if (turn == 3) return float2(1 - p.y, p.x);
    return p;
}

// One triangle that covers the full picture.
V full(uint i : SV_VertexID) {
    V o;
    o.uv = float2(i == 1 ? 2 : 0, i == 2 ? 2 : 0);
    o.pos = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    o.puv = 0;
    o.uv = on_panel(o.uv);
    return o;
}

// Four corners around the pointer.
V area(uint i : SV_VertexID) {
    V o;
    float2 c = float2(i & 1, i >> 1);
    o.uv = lerp(place.xy, place.zw, c);
    o.puv = lerp(corner.xy, corner.zw, c);
    o.pos = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    o.uv = on_panel(o.uv);
    return o;
}

float3 screen(float2 uv) {
    float3 c;
    if (taps.x == 0) {
        c = desk.SampleLevel(soft, uv, 0).rgb;
    } else {
        float2 d = float2(taps.x, -taps.y);
        c = (desk.SampleLevel(soft, uv + taps, 0).rgb + desk.SampleLevel(soft, uv - taps, 0).rgb
            + desk.SampleLevel(soft, uv + d, 0).rgb + desk.SampleLevel(soft, uv - d, 0).rgb) / 4;
    }
    return c;
}

float3 with_pointer(V v) {
    float4 p = pointer_tex.SampleLevel(soft_edge, v.puv, 0);
    return screen(v.uv) * (1 - p.a) + p.rgb;
}

// BT.709, limited range (16 to 235).
static const float3 K = float3(0.2126, 0.7152, 0.0722);

float bright(float3 c) {
    return (dot(c, K) * 219 + 16) / 255;
}

float2 colour(float3 c) {
    float y = dot(c, K);
    return (float2((c.b - y) / 1.8556, (c.r - y) / 1.5748) * 224 + 128) / 255;
}

float y_full(V v) : SV_Target { return bright(screen(v.uv)); }
float2 uv_full(V v) : SV_Target { return colour(screen(v.uv)); }
float y_area(V v) : SV_Target { return bright(with_pointer(v)); }
float2 uv_area(V v) : SV_Target { return colour(with_pointer(v)); }

// Two pictures of the mirror. Only different pixels count. Alpha is not in the video.
void different(float4 position : SV_Position) {
    int3 p = int3(position.xy, 0);
    if (all(desk.Load(p).rgb == pointer_tex.Load(p).rgb)) discard;
}
