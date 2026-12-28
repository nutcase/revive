//! Bounded diagnostic for a local raw ROM0 or our synthetic boot image.
use ps2_core::{Machine, Media, ROM_BYTES};
use std::{
    env,
    fs::File,
    io::{Read, Write},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1).peekable();
    let usage = "usage: boot [--ee-only | --iso image.iso [--cd|--dvd]] [--pad STEP:HEX ...] [--field N] ROM0.bin [positive step-limit [frame.ppm]]";
    let ee_only = args.next_if(|a| a == "--ee-only").is_some();
    let iso = if !ee_only && args.next_if(|a| a == "--iso").is_some() {
        Some(args.next().ok_or(usage)?)
    } else {
        None
    };
    let media = if iso.is_none() {
        None
    } else if args.next_if(|a| a == "--cd").is_some() {
        Some(Media::Cd)
    } else if args.next_if(|a| a == "--dvd").is_some() {
        Some(Media::Dvd)
    } else {
        None
    };
    let mut inputs = Vec::new();
    while args.next_if(|a| a == "--pad").is_some() {
        let arg = args.next().ok_or(usage)?;
        let (step, mask) = arg.to_str().ok_or(usage)?.split_once(':').ok_or(usage)?;
        let step = step.parse::<usize>()?;
        if ee_only || step == 0 || inputs.last().is_some_and(|&(previous, _)| previous >= step) {
            return Err(usage.into());
        }
        inputs.push((step, u16::from_str_radix(mask, 16)?));
    }
    let mut inputs = inputs.into_iter().peekable();
    let field = if args.next_if(|a| a == "--field").is_some() {
        let n = args
            .next()
            .ok_or(usage)?
            .to_str()
            .ok_or(usage)?
            .parse::<u64>()?;
        if n == 0 {
            return Err(usage.into());
        }
        Some(n)
    } else if iso.is_some() {
        None
    } else {
        Some(1)
    };
    let path = args.next().ok_or(usage)?;
    let limit = match args.next() {
        Some(n) => n.to_str().ok_or("invalid limit")?.parse::<usize>()?,
        None if iso.is_some() => 400_000_000,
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
    let mut machine = if let Some(ref disc) = iso {
        Machine::from_iso(&bytes, disc, media)?
    } else if ee_only {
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
        if let Some((_, mask)) = inputs.next_if(|&(at, _)| at == step) {
            machine.set_pad_buttons(mask);
            println!("step {step}: port 0 buttons {mask:#06x}");
        }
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
            Ok(false) if field.is_some_and(|n| machine.drawn_fields() >= n) => {
                println!(
                    "step {step}: {} drawn field at {pc:#010x}",
                    if field == Some(1) {
                        "first".to_string()
                    } else {
                        format!("#{}", machine.drawn_fields())
                    }
                );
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
    if iso.is_some() {
        println!("ISO sectors read: {}", machine.sectors_read());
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
