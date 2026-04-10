// Installs native fl .dll if "install-fl" passed.
// Runs regular nih xtask otherwise.
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

fn main() -> nih_plug_xtask::Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() > 1 && (args[1] == "install-fl") {
        copy_latest_sflt_dll();
        Ok(())
    } else {
        nih_plug_xtask::main()
    }
}

fn copy_latest_sflt_dll() {
    let fl_plugin_name = "SFLT";

    let generators_dir = match find_latest_fl_studio_generators() {
        Some(dir) => dir,
        None => {
            eprintln!("❌ Could not automatically locate any FL Studio installation.");
            eprintln!("   Make sure FL Studio is installed under Program Files\\Image-Line\\");
            eprintln!(
                "   (or set FL_STUDIO_GENERATORS env var to your ...\\Plugins\\Fruity\\Generators folder)"
            );
            return;
        }
    };

    println!(
        "→ Detected FL Studio Generators folder: {}",
        generators_dir.display()
    );

    let fl_install_dir = generators_dir.join(fl_plugin_name);
    let fl_dll_dest = fl_install_dir.join(format!("{}_x64.dll", fl_plugin_name));

    println!("Looking for latest sflt_fl.dll...");

    let sources = get_latest_sflt_dll_sources();

    let mut latest_dll: Option<(PathBuf, String)> = None;
    let mut latest_time: Option<std::time::SystemTime> = None;

    for (path, profile) in &sources {
        if let Ok(meta) = path.metadata() {
            if let Ok(modified) = meta.modified() {
                if latest_time.is_none() || modified > latest_time.unwrap() {
                    latest_time = Some(modified);
                    latest_dll = Some((path.clone(), profile.clone()));
                }
            }
        }
    }

    let (src_dll, profile) = match latest_dll {
        Some(pair) => pair,
        None => {
            eprintln!("❌ No sflt_fl.dll found in any target/*/ directory");
            eprintln!("   (Did you run `cargo build -p sflt-fl ...` first?)");
            return;
        }
    };

    println!("→ Latest: {} ({})", src_dll.display(), profile);

    let _ = fs::create_dir_all(&fl_install_dir);

    if fl_dll_dest.exists() {
        let _ = fs::remove_file(&fl_dll_dest);
        println!("→ Removed old SFLT_x64.dll");
    }

    if fs::copy(&src_dll, &fl_dll_dest).is_ok() {
        println!("✅ Copied {} to:\n   {}", profile, fl_dll_dest.display());
    } else {
        eprintln!("❌ Failed to copy to {}", fl_dll_dest.display());
        return;
    }

    if let Ok(status) = Command::new("upx").arg("-5").arg(&fl_dll_dest).status() {
        if status.success() {
            println!("✅ UPX -5 compression applied to {}", fl_dll_dest.display());
        } else {
            println!("⚠️ UPX ran but failed");
        }
    } else {
        println!("⚠️ UPX not found in PATH. Install with: `winget install -e --id UPX.UPX`");
    }
}

fn find_latest_fl_studio_generators() -> Option<PathBuf> {
    // override via env
    if let Ok(custom) = env::var("FL_STUDIO_GENERATORS") {
        let path = PathBuf::from(custom);
        println!("→ Using FL_STUDIO_GENERATORS override: {}", path.display());
        return Some(path);
    }

    // idk how it works for mac it probably doesn't
    let program_files = env::var("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\Program Files"));

    let image_line_dir = program_files.join("Image-Line");

    if !image_line_dir.exists() {
        return None;
    }

    let mut candidates: Vec<(PathBuf, std::time::SystemTime)> = vec![];

    if let Ok(entries) = fs::read_dir(&image_line_dir) {
        for entry in entries.flatten() {
            let fl_dir = entry.path();
            if fl_dir.is_dir() {
                let name = fl_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if name.starts_with("FL Studio") {
                    let generators = fl_dir.join("Plugins").join("Fruity").join("Generators");
                    let modified = fs::metadata(&fl_dir)
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

                    candidates.push((generators, modified));
                }
            }
        }
    }

    if candidates.is_empty() {
        return None;
    }

    candidates.sort_by(|a, b| b.1.cmp(&a.1));
    Some(candidates[0].0.clone())
}

fn get_latest_sflt_dll_sources() -> Vec<(PathBuf, String)> {
    let mut sources = vec![];
    let target_dir = Path::new("target");

    if !target_dir.exists() {
        return sources;
    }

    if let Ok(entries) = fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            let profile_path = entry.path();
            if profile_path.is_dir() {
                let dll_path = profile_path.join("sflt_fl.dll");
                if dll_path.exists() {
                    let profile = profile_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown")
                        .to_string();
                    sources.push((dll_path, profile));
                }
            }
        }
    }
    sources
}
