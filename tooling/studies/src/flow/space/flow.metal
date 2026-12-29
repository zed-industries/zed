#include <metal_stdlib>
using namespace metal;

// A lattice of cells passes on shares of the fluid in 19 directions (lattice
// Boltzmann). Swirls that are smaller than a cell are added as viscosity
// (Smagorinsky). Rebuilding the shares from the stress alone would need less
// viscosity, but at this speed it makes waves grow in an empty tunnel.

constant int3 WAYS[19] = {
    int3(0), int3(1, 0, 0), int3(-1, 0, 0), int3(0, 1, 0), int3(0, -1, 0),
    int3(0, 0, 1), int3(0, 0, -1), int3(1, 1, 0), int3(-1, -1, 0), int3(1, -1, 0),
    int3(-1, 1, 0), int3(1, 0, 1), int3(-1, 0, -1), int3(1, 0, -1), int3(-1, 0, 1),
    int3(0, 1, 1), int3(0, -1, -1), int3(0, 1, -1), int3(0, -1, 1)};
// The same directions, seen in a mirror across the span.
constant int MIRRORED[19] = {0, 1, 2, 4, 3, 5, 6, 9, 10, 7, 8, 11, 12, 13, 14, 18, 17, 16, 15};
constant float WEIGHTS[19] = {
    1. / 3,  1. / 18, 1. / 18, 1. / 18, 1. / 18, 1. / 18, 1. / 18, 1. / 36, 1. / 36, 1. / 36,
    1. / 36, 1. / 36, 1. / 36, 1. / 36, 1. / 36, 1. / 36, 1. / 36, 1. / 36, 1. / 36};
constant int OPPOSITE[19] = {0, 2, 1, 4, 3, 6, 5, 8, 7, 10, 9, 12, 11, 14, 13, 16, 15, 18, 17};
constant float SMALL_SWIRLS = 0.16;
constant int WAVES = 16;
constant float CALM_CELLS = 10;
constant float CALM_SHARE = 0.2;

// Matches `Numbers` in `card.rs`.
struct Numbers {
    int size[3];
    // How long a cell keeps its stress.
    float time;
    float speed;
    float step;
    // How many of the two walls along the span are mirrors.
    int mirrors;
    int is_open;
    // Of a propeller, or minus one for a wing.
    int blades;
    float centre[3];
    // How wide the force of a blade is spread, in cells.
    float spread;
    // How far the blades have turned, or how much a wing is swept.
    float angle;
    float hand;
    int stations;
    float reach;
    // How much the newest flow counts in the mean.
    float share;
    float probe[3];
    int sample;
};

// Matches `Wave` in `card.rs`.
struct Wave {
    packed_float3 push;
    packed_float3 length;
    float phase;
};

static float balance(int way, float density, float3 speed) {
    float along = 3 * dot(float3(WAYS[way]), speed);
    return WEIGHTS[way] * density * (1 + along + along * along / 2 - 1.5 * dot(speed, speed));
}

// How much a cell throws back. Cells that are half solid count as solid, so that
// nothing leaks through a thin part. Others follow Noble and Torczynski.
static float wall(uchar solid, float time) {
    float share = solid / 255.0;
    return share > 0.45 ? 1 : share * (time - 0.5) / (1 - share + time - 0.5);
}

static int place(int3 cell, constant Numbers &numbers) {
    return cell.x + numbers.size[0] * (cell.y + numbers.size[1] * cell.z);
}

// The free flow, with waves that make it as turbulent as a person wants.
static float3 free_flow(int3 cell, constant Numbers &numbers, constant Wave *waves) {
    float3 speed = float3(numbers.speed, 0, 0);
    float3 at = float3(cell) - float3(numbers.speed * numbers.step, 0, 0);
    for (int index = 0; index < WAVES; index++) {
        float phase = dot(float3(waves[index].length), at) + waves[index].phase;
        speed += float3(waves[index].push) * cos(phase);
    }
    return speed;
}

// The force on the fluid in a cell that is known from the calculation: of
// turning blades, or of the lift along a wing (actuator lines).
static float3 blade_force(int3 cell, constant Numbers &numbers, const device float2 *stations) {
    float3 from = float3(cell) - float3(numbers.centre[0], numbers.centre[1], numbers.centre[2]);
    float width = numbers.spread;
    if (numbers.blades < 0) {
        float2 beside = float2(from.x - from.y * numbers.angle, from.z);
        float far = dot(beside, beside);
        if (from.y < 0 || from.y >= numbers.reach || far > 9 * width * width)
            return float3(0);
        float2 push = stations[int(from.y / numbers.reach * numbers.stations)];
        push *= exp(-far / (width * width)) / (M_PI_F * width * width);
        return float3(push.x, 0, push.y);
    }
    if (numbers.blades == 0 || abs(from.x) > 3 * width || length(from.yz) > numbers.reach + 3 * width)
        return float3(0);
    float3 force = float3(0);
    for (int blade = 0; blade < numbers.blades; blade++) {
        float angle = numbers.angle + 2 * M_PI_F * blade / numbers.blades;
        float sine = sin(angle), cosine = cos(angle);
        float along = from.y * sine * numbers.hand + from.z * cosine;
        if (along < 0 || along >= numbers.reach)
            continue;
        float beside = from.y * cosine * numbers.hand - from.z * sine;
        float far = from.x * from.x + beside * beside;
        float2 push = stations[int(along / numbers.reach * numbers.stations)];
        push *= exp(-far / (width * width)) / (M_PI_F * width * width);
        force += float3(push.x, push.y * cosine * numbers.hand, -push.y * sine);
    }
    return force;
}

kernel void start(device float *next [[buffer(0)]],
                  constant Numbers &numbers [[buffer(1)]],
                  uint3 at [[thread_position_in_grid]]) {
    int cells = numbers.size[0] * numbers.size[1] * numbers.size[2];
    int index = place(int3(at), numbers);
    for (int way = 0; way < 19; way++)
        next[way * cells + index] = balance(way, 1, float3(numbers.speed, 0, 0));
}

kernel void run(const device float *shares [[buffer(0)]],
                constant Numbers &numbers [[buffer(1)]],
                const device uchar *solid [[buffer(2)]],
                device float *next [[buffer(3)]],
                constant Wave *waves [[buffer(4)]],
                const device float2 *stations [[buffer(5)]],
                uint3 at [[thread_position_in_grid]]) {
    int3 cell = int3(at), size = int3(numbers.size[0], numbers.size[1], numbers.size[2]);
    int cells = size.x * size.y * size.z;
    int index = place(cell, numbers);
    if (cell.x == 0) {
        float3 speed = free_flow(cell, numbers, waves);
        for (int way = 0; way < 19; way++)
            next[way * cells + index] = balance(way, 1, speed);
        return;
    }
    bool is_side = (cell.y == 0 && numbers.mirrors < 1) ||
                   (cell.y == size.y - 1 && numbers.mirrors < 2) || cell.z == 0 ||
                   cell.z == size.z - 1;
    if (is_side) {
        float3 speed = float3(numbers.speed, 0, 0);
        if (numbers.is_open) {
            // As much flows in or out as the flow inside asks for.
            int3 inside = clamp(cell, int3(1), size - 2);
            int from = place(inside, numbers);
            float density = 0;
            speed = float3(0);
            for (int way = 0; way < 19; way++) {
                float share = shares[way * cells + from];
                density += share;
                speed += share * float3(WAYS[way]);
            }
            speed /= density;
        }
        for (int way = 0; way < 19; way++)
            next[way * cells + index] = balance(way, 1, speed);
        return;
    }
    // Everything can leave at the end.
    int3 taken = cell;
    if (cell.x == size.x - 1)
        taken.x = size.x - 2;
    float here[19];
    float density = 0;
    float3 speed = float3(0);
    for (int way = 0; way < 19; way++) {
        int3 from = taken - WAYS[way];
        int coming = way;
        if (from.y < 0 || from.y == size.y) {
            from.y = clamp(from.y, 0, size.y - 1);
            coming = MIRRORED[way];
        }
        here[way] = shares[coming * cells + place(from, numbers)];
        density += here[way];
        speed += here[way] * float3(WAYS[way]);
    }
    speed /= density;
    float3 sides = float3(0), corners = float3(0);
    for (int way = 0; way < 19; way++) {
        float extra = here[way] - balance(way, density, speed);
        float3 c = float3(WAYS[way]);
        sides += extra * c * c;
        corners += extra * c.xyz * c.yzx;
    }
    float stress = sqrt(dot(sides, sides) + 2 * dot(corners, corners));
    float swirls = 18 * M_SQRT2_F * SMALL_SWIRLS * SMALL_SWIRLS * stress / density;
    float time = 0.5 * (numbers.time + sqrt(numbers.time * numbers.time + swirls));
    float kept = 1 - 1 / time;
    float3 pushed = speed + blade_force(cell, numbers, stations) / density;
    // Near the open sides the pressure goes back to that of the free flow, so
    // that sound does not run back and forth between them.
    float3 low = float3(cell), high = float3(size - 1 - cell);
    float edge = min(min(low.x, high.x), min(low.z, high.z));
    if (numbers.mirrors < 1) edge = min(edge, low.y);
    if (numbers.mirrors < 2) edge = min(edge, high.y);
    float calm = saturate(1 - edge / CALM_CELLS);
    float evened = mix(density, 1, CALM_SHARE * calm * calm);
    float back = wall(solid[index], time);
    for (int way = 0; way < 19; way++) {
        float extra = here[way] - balance(way, density, speed);
        float flowing = balance(way, evened, pushed) + kept * extra;
        next[way * cells + index] = mix(flowing, here[OPPOSITE[way]], back);
    }
}

// The speed and the density in each cell, and their means.
kernel void observe(const device float *shares [[buffer(0)]],
                    constant Numbers &numbers [[buffer(1)]],
                    device float4 *now [[buffer(2)]],
                    device float4 *mean [[buffer(3)]],
                    const device uchar *solid [[buffer(4)]],
                    uint3 at [[thread_position_in_grid]]) {
    int cells = numbers.size[0] * numbers.size[1] * numbers.size[2];
    int index = place(int3(at), numbers);
    float density = 0;
    float3 speed = float3(0);
    for (int way = 0; way < 19; way++) {
        float share = shares[way * cells + index];
        density += share;
        speed += share * float3(WAYS[way]);
    }
    // What is thrown back in a wall is not a flow.
    speed *= wall(solid[index], numbers.time) < 1 ? 1 / density : 0;
    now[index] = float4(speed, density);
    mean[index] = mix(mean[index], float4(speed, dot(speed, speed)), numbers.share);
}

kernel void probe(const device float4 *now [[buffer(0)]],
                  constant Numbers &numbers [[buffer(1)]],
                  device float4 *samples [[buffer(2)]]) {
    float3 at = float3(numbers.probe[0], numbers.probe[1], numbers.probe[2]);
    int3 corner = int3(at);
    float3 part = at - float3(corner);
    float4 sum = float4(0);
    for (int index = 0; index < 8; index++) {
        int3 step = int3(index & 1, index >> 1 & 1, index >> 2);
        float3 near = mix(1 - part, part, float3(step));
        sum += now[place(corner + step, numbers)] * near.x * near.y * near.z;
    }
    samples[numbers.sample] = sum;
}
