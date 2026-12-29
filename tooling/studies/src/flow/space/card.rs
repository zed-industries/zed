//! Lets the flow of a [`Setup`] run on the graphics card.

use std::{ffi::c_void, mem, ptr::NonNull, slice};

use objc2::{
    rc::{Retained, autoreleasepool},
    runtime::ProtocolObject,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue,
    MTLComputeCommandEncoder, MTLComputePipelineState, MTLCreateSystemDefaultDevice, MTLDevice,
    MTLLibrary, MTLResourceOptions, MTLSize,
};

use super::{PushedBy, SAMPLE_STEPS, Setup};
use crate::Result;

const GROUP: MTLSize = MTLSize {
    width: 32,
    height: 4,
    depth: 4,
};
const WAVES: usize = 16;
/// How much a person's screen may wait for the flow, in seconds.
const BATCH_TIME: f64 = 0.012;
const MOST_ROUNDS: usize = 8;

type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
type Pipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;

/// Matches `Numbers` in `flow.metal`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Numbers {
    size: [i32; 3],
    time: f32,
    speed: f32,
    step: f32,
    mirrors: i32,
    is_open: i32,
    blades: i32,
    centre: [f32; 3],
    spread: f32,
    angle: f32,
    hand: f32,
    stations: i32,
    reach: f32,
    share: f32,
    probe: [f32; 3],
    sample: i32,
}

/// Matches `Wave` in `flow.metal`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Wave {
    push: [f32; 3],
    length: [f32; 3],
    phase: f32,
}

/// What the flow is like in every cell: its speed and its density, or for a
/// mean its speed and the square of it.
pub type Cells = [[f32; 4]];

pub struct Card {
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    run: Pipeline,
    observe: Pipeline,
    probe: Pipeline,
    shares: Buffer,
    next: Buffer,
    solid: Buffer,
    stations: Buffer,
    now: Buffer,
    mean: Buffer,
    samples: Buffer,
    waves: [Wave; WAVES],
    numbers: Numbers,
    cells: usize,
    grid: MTLSize,
    /// How much each step turns the blades.
    turning: f64,
    angle: f64,
    batch: Option<Batch>,
    /// How often [`SAMPLE_STEPS`] fit into one batch.
    rounds: usize,
    pub steps: usize,
}

struct Batch {
    commands: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    rounds: usize,
}

fn failed(what: &str) -> String {
    format!("The graphics card could not {what}.")
}

fn as_bytes<T: Copy>(content: &T) -> (NonNull<c_void>, usize) {
    (NonNull::from(content).cast(), mem::size_of::<T>())
}

impl Card {
    pub fn new(setup: &Setup) -> Result<Self> {
        let device =
            MTLCreateSystemDefaultDevice().ok_or("The 3D wind tunnel needs a Mac with Metal.")?;
        let source = NSString::from_str(include_str!("flow.metal"));
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|error| format!("The flow could not be prepared: {error}"))?;
        let pipeline = |name: &str| -> Result<Pipeline> {
            let function = library.newFunctionWithName(&NSString::from_str(name));
            device
                .newComputePipelineStateWithFunction_error(
                    &*function.ok_or_else(|| failed("prepare the flow"))?,
                )
                .map_err(|error| format!("The flow could not be prepared: {error}"))
        };
        let cells: usize = setup.size.iter().product();
        let buffer = |length: usize, options| {
            let buffer = device.newBufferWithLength_options(length, options);
            buffer.ok_or_else(|| "The graphics card has no room for this wind tunnel.".to_owned())
        };
        let shares = 19 * cells * mem::size_of::<f32>();
        let shared = MTLResourceOptions::StorageModeShared;
        let own = MTLResourceOptions::StorageModePrivate;
        let each = mem::size_of::<[f32; 4]>();
        let [width, height, depth] = setup.size;
        let mut card = Self {
            queue: device.newCommandQueue().ok_or_else(|| failed("start"))?,
            run: pipeline("run")?,
            observe: pipeline("observe")?,
            probe: pipeline("probe")?,
            shares: buffer(shares, own)?,
            next: buffer(shares, own)?,
            solid: buffer(cells, shared)?,
            stations: buffer(Setup::STATIONS * mem::size_of::<[f32; 2]>(), shared)?,
            now: buffer(cells * each, shared)?,
            mean: buffer(cells * each, shared)?,
            samples: buffer(MOST_ROUNDS * each, shared)?,
            waves: [Wave::default(); WAVES],
            numbers: Numbers::default(),
            cells,
            grid: MTLSize {
                width,
                height,
                depth,
            },
            turning: 0.,
            angle: 0.,
            batch: None,
            rounds: 1,
            steps: 0,
        };
        card.place(setup)?;
        let start = pipeline("start")?;
        autoreleasepool(|_| {
            let commands = card
                .queue
                .commandBuffer()
                .ok_or_else(|| failed("start the flow"))?;
            card.encode(&commands, &start, &[&card.shares], true)?;
            card.encode(&commands, &card.observe, &card.observed(), true)?;
            commands.commit();
            card.batch = Some(Batch {
                commands,
                rounds: 0,
            });
            card.wait()
        })?;
        Ok(card)
    }

    /// Puts something of the same size into the flow, which goes on.
    pub fn place(&mut self, setup: &Setup) -> Result<()> {
        self.wait()?;
        write(&self.solid, &setup.solid)?;
        let mut numbers = Numbers {
            size: setup.size.map(|side| side as i32),
            time: setup.stress_time(),
            speed: setup.free_speed(),
            mirrors: setup.mirrors,
            is_open: setup.is_open.into(),
            share: 1.,
            ..self.numbers
        };
        numbers.blades = 0;
        self.turning = 0.;
        if let Some(push) = &setup.push {
            numbers.centre = setup.origin.map(|side| side as f32);
            numbers.spread = push.spread;
            numbers.stations = Setup::STATIONS as i32;
            numbers.reach = push.reach;
            match push.by {
                PushedBy::Blades {
                    count,
                    hand,
                    turning,
                } => {
                    numbers.blades = count as i32;
                    numbers.hand = hand;
                    self.turning = turning;
                }
                PushedBy::Wing { slope } => {
                    numbers.blades = -1;
                    self.angle = slope;
                }
            }
            write(&self.stations, &push.stations)?;
        }
        self.numbers = numbers;
        self.waves = waves(setup);
        Ok(())
    }

    /// The buffers that `observe` takes.
    fn observed(&self) -> [&Buffer; 5] {
        [
            &self.shares,
            &self.shares,
            &self.now,
            &self.mean,
            &self.solid,
        ]
    }

    /// Encodes one kernel. The second buffer stands for the numbers.
    fn encode(
        &self,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        pipeline: &Pipeline,
        buffers: &[&Buffer],
        is_grid: bool,
    ) -> Result<()> {
        let encoder = commands
            .computeCommandEncoder()
            .ok_or_else(|| failed("run the flow"))?;
        encoder.setComputePipelineState(pipeline);
        for (index, buffer) in buffers.iter().enumerate() {
            // SAFETY: The kernels read and write inside of the grid, which all
            // buffers have room for.
            unsafe { encoder.setBuffer_offset_atIndex(Some(buffer), 0, index) };
        }
        let (bytes, length) = as_bytes(&self.numbers);
        let (waves, waves_length) = as_bytes(&self.waves);
        // SAFETY: Metal copies the bytes, whose types match those of the shader.
        unsafe {
            encoder.setBytes_length_atIndex(bytes, length, 1);
            if buffers.len() > 5 {
                encoder.setBytes_length_atIndex(waves, waves_length, 4);
            }
        }
        let one = MTLSize {
            width: 1,
            height: 1,
            depth: 1,
        };
        if is_grid {
            encoder.dispatchThreads_threadsPerThreadgroup(self.grid, GROUP);
        } else {
            encoder.dispatchThreads_threadsPerThreadgroup(one, one);
        }
        encoder.endEncoding();
        Ok(())
    }

    /// Sends the next steps to the graphics card. `share` is how much each new
    /// look at the flow counts in the mean.
    pub fn go_on(&mut self, probe: [f32; 3], share: impl Fn(usize) -> f32) -> Result<()> {
        self.wait()?;
        self.numbers.probe = probe;
        autoreleasepool(|_| {
            let commands = self
                .queue
                .commandBuffer()
                .ok_or_else(|| failed("run the flow"))?;
            for round in 0..self.rounds {
                for _ in 0..SAMPLE_STEPS {
                    // A larger number would have no digits left for the waves.
                    self.numbers.step = (self.steps % (1 << 20)) as f32;
                    self.numbers.angle = self.angle as f32;
                    let buffers = [
                        &self.shares,
                        &self.shares,
                        &self.solid,
                        &self.next,
                        &self.solid,
                        &self.stations,
                    ];
                    self.encode(&commands, &self.run, &buffers, true)?;
                    mem::swap(&mut self.shares, &mut self.next);
                    self.steps += 1;
                    self.angle = (self.angle + self.turning) % std::f64::consts::TAU;
                }
                self.numbers.share = share(self.steps);
                self.numbers.sample = round as i32;
                self.encode(&commands, &self.observe, &self.observed(), true)?;
                let buffers = [&self.now, &self.now, &self.samples];
                self.encode(&commands, &self.probe, &buffers, false)?;
            }
            commands.commit();
            self.batch = Some(Batch {
                commands,
                rounds: self.rounds,
            });
            Ok(())
        })
    }

    pub fn is_busy(&self) -> bool {
        self.batch.as_ref().is_some_and(|batch| {
            let status = batch.commands.status();
            status != MTLCommandBufferStatus::Completed && status != MTLCommandBufferStatus::Error
        })
    }

    /// Waits for the last steps. Returns what the probe saw in them.
    fn finish(&mut self) -> Result<usize> {
        let Some(batch) = self.batch.take() else {
            return Ok(0);
        };
        batch.commands.waitUntilCompleted();
        if let Some(error) = batch.commands.error() {
            return Err(format!("The flow stopped: {error}"));
        }
        let seconds = batch.commands.GPUEndTime() - batch.commands.GPUStartTime();
        if batch.rounds > 0 && seconds > 0. {
            let fitting = BATCH_TIME * batch.rounds as f64 / seconds;
            self.rounds = (fitting as usize).clamp(1, MOST_ROUNDS);
        }
        Ok(batch.rounds)
    }

    fn wait(&mut self) -> Result<()> {
        self.finish().map(|_| ())
    }

    pub fn samples(&mut self) -> Result<Vec<[f32; 4]>> {
        let count = self.finish()?;
        Ok(read::<[f32; 4]>(&self.samples, MOST_ROUNDS)[..count].to_vec())
    }

    /// Only while the graphics card is not busy.
    pub fn now(&self) -> &Cells {
        debug_assert!(self.batch.is_none());
        read(&self.now, self.cells)
    }

    pub fn mean(&self) -> &Cells {
        debug_assert!(self.batch.is_none());
        read(&self.mean, self.cells)
    }

    /// How far the blades have turned, in the direction of the drawing.
    pub fn turned(&self) -> f64 {
        self.angle * f64::from(self.numbers.hand)
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        // The buffers must outlive the steps that use them.
        if let Some(batch) = &self.batch {
            batch.commands.waitUntilCompleted();
        }
    }
}

fn read<T: Copy>(buffer: &Buffer, count: usize) -> &[T] {
    assert!(count * mem::size_of::<T>() <= buffer.length());
    // SAFETY: The buffer is shared and long enough, every pattern of bits is a
    // number, and nothing writes to it while the graphics card has no work.
    unsafe { slice::from_raw_parts(buffer.contents().cast().as_ptr(), count) }
}

fn write<T: Copy>(buffer: &Buffer, content: &[T]) -> Result<()> {
    if mem::size_of_val(content) > buffer.length() {
        return Err("The part does not fit into this wind tunnel.".into());
    }
    // SAFETY: The buffer is shared, long enough, and not used at the moment.
    unsafe {
        let target = buffer.contents().cast::<T>().as_ptr();
        std::ptr::copy_nonoverlapping(content.as_ptr(), target, content.len());
    }
    Ok(())
}

/// Waves of different lengths and directions whose sum varies as much as the
/// free flow should. Each pushes along its front, as in a fluid.
fn waves(setup: &Setup) -> [Wave; WAVES] {
    let mut seed = 0x2545_F491_u32;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32
    };
    let strength = setup.turbulence as f32 * setup.free_speed();
    let push = strength * (6. / WAVES as f32).sqrt();
    let longest = setup.size[1].min(setup.size[2]) as f32 / 2.;
    std::array::from_fn(|_| {
        let mut direction = || {
            let up = 2. * random() - 1.;
            let (sine, cosine) = (std::f32::consts::TAU * random()).sin_cos();
            let flat = (1. - up * up).sqrt();
            [flat * cosine, flat * sine, up]
        };
        let (along, other) = (direction(), direction());
        let across = [
            along[1] * other[2] - along[2] * other[1],
            along[2] * other[0] - along[0] * other[2],
            along[0] * other[1] - along[1] * other[0],
        ];
        let size = across.iter().map(|side| side * side).sum::<f32>().sqrt();
        let length = 8. * (longest / 8.).max(1.).powf(random());
        Wave {
            push: across.map(|side| side / size.max(1e-6) * push),
            length: along.map(|side| side * std::f32::consts::TAU / length),
            phase: std::f32::consts::TAU * random(),
        }
    })
}
