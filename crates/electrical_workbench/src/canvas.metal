#include <metal_stdlib>
using namespace metal;

// Matches `Shape` in `drawing.rs`.
struct Shape {
    packed_float2 origin;
    packed_float2 first;
    packed_float2 second;
    float radius;
    float extra;
    float shown_from;
    uint kind;
};

constant uint LINE = 0;
constant uint ARC = 1;
constant uint DISC = 2;
constant uint RECTANGLE = 4;
constant uint CROSS = 5;
constant float CROSS_ARM = 5.0;

// Matches `Camera` in `canvas_renderer.rs`.
struct Camera {
    float2 origin;
    float2 size;
    float scale;
    float point_size;
};

struct ShapeVertex {
    float4 position [[position]];
    // Pixels from the center of the shape, along its own axes.
    float2 offset;
    float2 first;
    float2 second;
    float radius;
    float half_width;
    uint kind [[flat]];
};

static float4 to_clip_space(float2 pixels, constant Camera &camera) {
    float2 clip = pixels / camera.size * 2.0 - 1.0;
    return float4(clip.x, -clip.y, 0.0, 1.0);
}

vertex ShapeVertex shape_vertex(uint vertex_id [[vertex_id]],
                                uint shape_id [[instance_id]],
                                constant Shape *shapes [[buffer(0)]],
                                constant Camera &camera [[buffer(1)]]) {
    constant Shape &shape = shapes[shape_id];
    float2 corner = float2(vertex_id & 1, vertex_id >> 1) * 2.0 - 1.0;
    float2 origin = (float2(shape.origin) - camera.origin) * camera.scale;

    ShapeVertex result;
    result.kind = shape.kind;
    result.first = float2(0.0);
    result.second = float2(0.0);
    result.radius = 0.0;
    result.half_width = 0.0;

    // Every box is one pixel larger than its shape, for the soft edge.
    float2 position;
    if (shape.kind == LINE) {
        float2 end = (float2(shape.first) - camera.origin) * camera.scale;
        float2 along = end - origin;
        float length_along = length(along);
        float2 x_axis = length_along > 1e-4 ? along / length_along : float2(1.0, 0.0);
        float2 y_axis = float2(-x_axis.y, x_axis.x);
        result.half_width = max(shape.radius * camera.scale, 1.0) / 2.0;
        result.first = float2(length_along / 2.0, 0.0);
        result.offset = corner * (result.first + result.half_width + 1.0);
        position = (origin + end) / 2.0 + x_axis * result.offset.x + y_axis * result.offset.y;
    } else if (shape.kind == RECTANGLE) {
        result.first = float2(shape.first) * camera.scale / 2.0;
        result.radius = shape.radius * camera.scale;
        result.offset = corner * (result.first + 1.0);
        float sine = sin(shape.extra);
        float cosine = cos(shape.extra);
        position = origin + float2(result.offset.x * cosine - result.offset.y * sine,
                                   result.offset.x * sine + result.offset.y * cosine);
    } else if (shape.kind == CROSS) {
        result.radius = CROSS_ARM * camera.point_size;
        result.half_width = max(camera.point_size, 1.0) / 2.0;
        result.offset = corner * (result.radius + 1.0);
        position = origin + result.offset;
    } else {
        result.radius = shape.radius * camera.scale;
        if (shape.kind != DISC) {
            result.half_width = max(shape.extra * camera.scale, 1.0) / 2.0;
        }
        result.first = float2(shape.first) * camera.scale;
        result.second = float2(shape.second) * camera.scale;
        result.offset = corner * (result.radius + result.half_width + 1.0);
        position = origin + result.offset;
    }
    result.position = to_clip_space(position, camera);
    return result;
}

static float turn_from(float start, float angle) {
    float turn = 2.0 * M_PI_F;
    return fmod(angle - start + 2.0 * turn, turn);
}

static float coverage(ShapeVertex shape) {
    float distance;
    if (shape.kind == LINE) {
        float past_end = max(abs(shape.offset.x) - shape.first.x, 0.0);
        distance = length(float2(past_end, shape.offset.y)) - shape.half_width;
    } else if (shape.kind == RECTANGLE) {
        float2 past_corner = abs(shape.offset) - shape.first + shape.radius;
        distance = length(max(past_corner, 0.0)) +
                   min(max(past_corner.x, past_corner.y), 0.0) - shape.radius;
    } else if (shape.kind == CROSS) {
        float2 from_center = abs(shape.offset);
        distance = min(max(from_center.x - shape.radius, from_center.y - shape.half_width),
                       max(from_center.y - shape.radius, from_center.x - shape.half_width));
    } else if (shape.kind == DISC) {
        distance = length(shape.offset) - shape.radius;
    } else {
        distance = abs(length(shape.offset) - shape.radius) - shape.half_width;
        if (shape.kind == ARC) {
            float start = atan2(shape.first.y, shape.first.x);
            float sweep = turn_from(start, atan2(shape.second.y, shape.second.x));
            float angle = turn_from(start, atan2(shape.offset.y, shape.offset.x));
            if (angle > sweep) {
                distance = min(length(shape.offset - shape.first),
                               length(shape.offset - shape.second)) - shape.half_width;
            }
        }
    }
    return saturate(0.5 - distance);
}

fragment float4 shape_fragment(ShapeVertex shape [[stage_in]],
                               constant float4 &color [[buffer(0)]]) {
    float alpha = coverage(shape) * color.a;
    return float4(color.rgb * alpha, alpha);
}

vertex float4 fill_vertex(uint vertex_id [[vertex_id]],
                          constant packed_float2 *corners [[buffer(0)]],
                          constant Camera &camera [[buffer(1)]]) {
    return to_clip_space((float2(corners[vertex_id]) - camera.origin) * camera.scale, camera);
}

fragment float4 fill_fragment(constant float4 &color [[buffer(0)]]) {
    return float4(color.rgb * color.a, color.a);
}

constant uint HEAT_COLORS = 7;

// Matches `HeatPlace` in `canvas_renderer.rs`.
struct HeatPlace {
    float2 origin;
    float2 size;
    float brightness;
};

static float3 heat_color(float2 pixel,
                         constant HeatPlace &place,
                         constant Camera &camera,
                         constant float4 *colors,
                         texture2d<float> heat) {
    constexpr sampler smooth(filter::linear, address::clamp_to_edge);
    float2 position = camera.origin + pixel / camera.scale;
    float share = heat.sample(smooth, (position - place.origin) / place.size).r;
    float step = saturate(share) * float(HEAT_COLORS - 1);
    uint first = min(uint(step), HEAT_COLORS - 2);
    float3 color = mix(colors[first].rgb, colors[first + 1].rgb, step - float(first));
    return color * place.brightness;
}

fragment float4 heat_fill_fragment(float4 position [[position]],
                                   constant HeatPlace &place [[buffer(0)]],
                                   constant Camera &camera [[buffer(1)]],
                                   constant float4 *colors [[buffer(2)]],
                                   texture2d<float> heat [[texture(0)]]) {
    return float4(heat_color(position.xy, place, camera, colors, heat), 1.0);
}

fragment float4 heat_shape_fragment(ShapeVertex shape [[stage_in]],
                                    constant HeatPlace &place [[buffer(0)]],
                                    constant Camera &camera [[buffer(1)]],
                                    constant float4 *colors [[buffer(2)]],
                                    texture2d<float> heat [[texture(0)]]) {
    float alpha = coverage(shape);
    return float4(heat_color(shape.position.xy, place, camera, colors, heat) * alpha, alpha);
}
