//! Bounded diagnostic for a local raw ROM0 or our synthetic boot image.
use ps2_core::{Machine, ROM_BYTES};
use std::{
    env,
    fs::File,
    io::{Read, Write},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1).peekable();
    let usage = "usage: boot [--ee-only] ROM0.bin [positive step-limit [frame.ppm]]";
    let ee_only = args.next_if(|a| a == "--ee-only").is_some();
    let path = args.next().ok_or(usage)?;
    let limit = match args.next() {
        Some(n) => n.to_str().ok_or("invalid limit")?.parse::<usize>()?,
        None => 25_000_000,
    };
    let output = args.next();
    if limit == 0 || args.next().is_some() {
        return Err(usage.into());
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(ROM_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let mut machine = if ee_only {
        Machine::from_ee_rom(&bytes)?
    } else {
        Machine::from_bios(&bytes)?
    };
    drop(bytes);
    println!("{} EE reset PC={:#010x}", env::consts::ARCH, machine.pc());
    let mut history = std::collections::VecDeque::with_capacity(16);
    let mut entered_kernel = false;
    let mut result = Err(format!("step limit {limit} exhausted"));
    for step in 1..=limit {
        let pc = machine.pc();
        if history.len() == 16 {
            history.pop_front();
        }
        history.push_back(pc);
        if !entered_kernel && pc == 0x8000_1000 {
            println!("step {step}: reached EE kernel entry address {pc:#010x}");
            entered_kernel = true;
        }
        match machine.step() {
            Ok(false) if machine.drawn_fields() > 0 => {
                println!("step {step}: first drawn field at {pc:#010x}");
                result = Ok(());
                break;
            }
            Ok(false) => {}
            Ok(true) => {
                println!("step {step}: debugger BREAK at {pc:#010x}");
                result = Ok(());
                break;
            }
            Err(err) => {
                result = Err(format!("step {step}: {err}"));
                break;
            }
        }
    }
    if let Some(pc) = machine.iop_pc() {
        println!(
            "IOP PC={pc:#010x}: {:?}",
            String::from_utf8_lossy(machine.iop_console())
        );
    }
    println!("KPUTCHAR: {:?}", String::from_utf8_lossy(machine.console()));
    if result.is_err() {
        eprintln!("Recent EE PCs: {history:08x?}");
    }
    result?;
    if let Some(output) = output {
        let mut file = File::create_new(output)?;
        let (width, height) = machine.dimensions();
        write!(file, "P6\n{width} {height}\n255\n")?;
        file.write_all(machine.rgb())?;
    }
    Ok(())
}
