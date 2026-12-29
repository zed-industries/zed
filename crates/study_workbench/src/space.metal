
// Matches `Sheet` in `space_renderer.rs`.
struct Sheet {
    float4 corner;
    float4 across;
    float4 down;
    // The number of values along both sides.
    float2 cells;
};

struct SheetVertex {
    float4 position [[position]];
    float2 place;
};

vertex SheetVertex sheet_vertex(uint id [[vertex_id]],
                                constant Sheet &sheet [[buffer(0)]],
                                constant View &view [[buffer(1)]]) {
    float2 place = float2(id & 1, id >> 1);
    // The values are at the middles of the cells.
    float2 cell = place * sheet.cells - 0.5;
    float3 point = sheet.corner.xyz + sheet.across.xyz * cell.x + sheet.down.xyz * cell.y;
    SheetVertex out;
    out.position = projected(point, view);
    out.place = place;
    return out;
}

fragment float4 sheet_fragment(SheetVertex in [[stage_in]],
                               texture2d<float> colors [[texture(0)]]) {
    constexpr sampler smooth(filter::linear, address::clamp_to_edge);
    float4 color = colors.sample(smooth, in.place);
    // A tilted layer reaches out of the tunnel, where nothing flows.
    if (color.a < 0.5) {
        discard_fragment();
    }
    return float4(color.rgb / color.a, 1.0);
}
