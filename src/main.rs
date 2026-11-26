#[cfg(not(unix))]
compile_error!("The experimental image tool currently requires Unix.");

#[cfg(unix)]
fn main() {
    if let Err(error) = run() {
        eprintln!("cubefs: {error}");
        std::process::exit(1);
    }
}

#[cfg(unix)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use awq::BranchType;
    use cubefs::image::Image;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    fn hash_string(hash: &[u8; 32]) -> String {
        hash.iter().map(|byte| format!("{byte:02x}")).collect()
    }
    fn parse_hash(text: &str) -> io::Result<[u8; 32]> {
        if text.len() != 64 || !text.is_ascii() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ID must contain 64 hexadecimal characters",
            ));
        }
        let mut hash = [0; 32];
        for (index, byte) in hash.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid ID"))?;
        }
        Ok(hash)
    }
    fn write_output(output: &str, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(output)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        let parent = Path::new(output)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)?.sync_all()?;
        Ok(())
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [command, path, size] if command == "create" => {
            let capacity = size.parse::<u64>()?;
            Image::create(Path::new(path), capacity)?;
            println!("Created empty image ({capacity} bytes).");
        }
        [command, path] if command == "check" => {
            let image = Image::open(Path::new(path))?;
            println!(
                "Image verified: {} objects, {} unique chunks, {} bytes used.",
                image.object_count(),
                image.chunk_count(),
                image.used_bytes()
            );
        }
        [command, path, input] if command == "put" => {
            if !std::fs::symlink_metadata(input)?.file_type().is_file() {
                return Err("Input must be a regular file, not a symlink or device.".into());
            }
            let mut image = Image::open(Path::new(path))?;
            let bytes = std::fs::read(input)?;
            let id = image.put(&bytes)?;
            println!("{}", hash_string(&id));
        }
        [command, path, id, output] if command == "get" => {
            let mut image = Image::open(Path::new(path))?;
            let bytes = image.get(&parse_hash(id)?)?;
            write_output(output, &bytes)?;
            println!("Object restored to a new file.");
        }
        [command, action, path] if command == "awq" && action == "init" => {
            let id = Image::open(Path::new(path))?.init_awq()?;
            println!("{}", hash_string(&id));
        }
        [command, action, path] if command == "awq" && action == "snapshot" => {
            let id = Image::open(Path::new(path))?.capture_snapshot()?;
            println!("{}", hash_string(&id));
        }
        [command, action, path] if command == "awq" && action == "snapshots" => {
            let image = Image::open(Path::new(path))?;
            for id in image.snapshot_ids() {
                println!("{}", hash_string(id));
            }
        }
        [command, action, path, id] if command == "awq" && action == "objects" => {
            let mut image = Image::open(Path::new(path))?;
            for object in image.snapshot_objects(&parse_hash(id)?)? {
                println!("{}", hash_string(&object));
            }
        }
        [command, action, path, snapshot, id, output] if command == "awq" && action == "get" => {
            let mut image = Image::open(Path::new(path))?;
            let bytes = image.get_from_snapshot(&parse_hash(snapshot)?, &parse_hash(id)?)?;
            write_output(output, &bytes)?;
            println!("Object restored to a new file.");
        }
        [command, action, path, id, output] if command == "awq" && action == "get-active" => {
            let mut image = Image::open(Path::new(path))?;
            let bytes = image.get_from_active(&parse_hash(id)?)?;
            write_output(output, &bytes)?;
            println!("Object restored to a new file.");
        }
        [command, action, path] if command == "awq" && action == "branches" => {
            let image = Image::open(Path::new(path))?;
            let state = image.awq_state().ok_or("AWQ is not initialized")?;
            for (index, branch) in state.branches.iter().enumerate() {
                let active = if index == state.active_main_index { " active" } else { "" };
                let details = match &branch.branch_type {
                    BranchType::Main => "main".to_owned(),
                    BranchType::Ephemeral { expiration_timestamp } => {
                        format!("ephemeral expires={expiration_timestamp}")
                    }
                    BranchType::Deployment { target_noun } => {
                        format!("deployment target={}", hash_string(target_noun.as_bytes()))
                    }
                };
                println!("{index} {} {details}{active}", hash_string(branch.root.as_bytes()));
            }
        }
        [command, action, path, root, expiration] if command == "awq" && action == "ephemeral" => {
            let index = Image::open(Path::new(path))?
                .spawn_ephemeral(&parse_hash(root)?, expiration.parse()?)?;
            println!("{index}");
        }
        [command, action, path, target] if command == "awq" && action == "deploy" => {
            let index = Image::open(Path::new(path))?.spawn_deployment(&parse_hash(target)?)?;
            println!("{index}");
        }
        [command, action, path, index, root] if command == "awq" && action == "set-root" => {
            Image::open(Path::new(path))?.set_branch_root(index.parse()?, &parse_hash(root)?)?;
        }
        [command, action, path, index] if command == "awq" && action == "promote" => {
            Image::open(Path::new(path))?.promote_deployment(index.parse()?)?;
        }
        [command, action, path, timestamp] if command == "awq" && action == "sweep" => {
            Image::open(Path::new(path))?.sweep_branches(timestamp.parse()?)?;
        }
        _ => return Err(
            "Usage: cubefs create <new-image> <bytes> | check <image> | put <image> <file> | get <image> <id> <new-output> | awq <init|snapshot|snapshots|objects|get|get-active|branches|ephemeral|deploy|set-root|promote|sweep> ...".into()
        ),
    }
    Ok(())
}
