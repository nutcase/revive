//! Run one ELF with a bounded instruction count and dump the GS debug surface.
use ps2_core::Machine;
use std::{env, fs, io::Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [input, output] = args.as_slice() else {
        return Err("usage: probe input.elf output.ppm".into());
    };
    let mut machine = Machine::from_elf(&fs::read(input)?)?;
    let count = machine.run_until_break(1_000_000)?;
    let mut file = fs::File::create_new(output)?;
    let (width, height) = machine.dimensions();
    write!(file, "P6\n{width} {height}\n255\n")?;
    file.write_all(machine.rgb())?;
    println!(
        "{}: BREAK after {count} instructions, {width}x{height} RGB -> {}",
        env::consts::ARCH,
        output.display()
    );
    Ok(())
}
