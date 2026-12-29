#include <metal_stdlib>
using namespace metal;

// Matches `Vertex` in `camera.rs`.
struct PartVertex {
    packed_float3 position;
    packed_float3 normal;
};

// Matches `Segment` in `camera.rs`.
struct Segment {
    packed_float3 start;
    packed_float3 end;
};

// Matches `View` in `depth_canvas.rs`.
struct View {
    float4 right;
    float4 up;
    float4 back;
    float4 target;
    // The size of the canvas and pixels per millimetre.
    float2 size;
    float scale;
    // The distance from the middle to the nearest and the farthest shape.
    float reach;
};

// Lines win against the faces that they lie on.
constant float LINE_LIFT = 0.0006;

static float4 projected(float3 point, constant View &view) {
    float3 offset = point - view.target.xyz;
    float2 pixels = float2(dot(offset, view.right.xyz), dot(offset, view.up.xyz)) * view.scale;
    float depth = 0.5 - dot(offset, view.back.xyz) / (2.0 * view.reach);
    return float4(pixels * 2.0 / view.size, depth, 1.0);
}

struct FaceVertex {
    float4 position [[position]];
    float3 normal;
};

vertex FaceVertex face_vertex(uint id [[vertex_id]],
                              const device PartVertex *vertices [[buffer(0)]],
                              constant View &view [[buffer(1)]]) {
    FaceVertex out;
    out.position = projected(float3(vertices[id].position), view);
    out.normal = float3(vertices[id].normal);
    return out;
}

fragment float4 face_fragment(FaceVertex in [[stage_in]],
                              constant float4 &color [[buffer(0)]],
                              constant View &view [[buffer(1)]]) {
    float3 normal = normalize(in.normal);
    // Light from the person's left shoulder tells the sides of a box apart.
    float3 light = normalize(view.back.xyz + 0.5 * view.up.xyz - 0.35 * view.right.xyz);
    float brightness = 0.4 + 0.65 * abs(dot(normal, light));
    return float4(min(color.rgb * brightness, 1.0) * color.a, color.a);
}

struct LineVertex {
    float4 position [[position]];
};

vertex LineVertex line_vertex(uint id [[vertex_id]],
                              uint instance [[instance_id]],
                              const device Segment *segments [[buffer(0)]],
                              constant View &view [[buffer(1)]],
                              constant float &width [[buffer(2)]]) {
    Segment segment = segments[instance];
    float4 start = projected(float3(segment.start), view);
    float4 end = projected(float3(segment.end), view);
    float2 along = (end.xy - start.xy) * view.size;
    float length_in_pixels = length(along);
    along = length_in_pixels > 0.0 ? along / length_in_pixels : float2(1.0, 0.0);
    float2 across = float2(-along.y, along.x);
    float side = (id & 1) ? 1.0 : -1.0;
    float forward = (id & 2) ? 1.0 : -1.0;
    LineVertex out;
    out.position = (id & 2) ? end : start;
    // The ends reach further by half a width, which closes the corners.
    out.position.xy += (across * side + along * forward) * width / view.size;
    out.position.z -= LINE_LIFT;
    return out;
}

fragment float4 line_fragment(LineVertex in [[stage_in]],
                              constant float4 &color [[buffer(0)]]) {
    return float4(color.rgb * color.a, color.a);
}
