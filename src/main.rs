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
                "Object ID must contain 64 hexadecimal characters",
            ));
        }
        let mut hash = [0; 32];
        for (index, byte) in hash.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid object ID"))?;
        }
        Ok(hash)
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
            let mut file = OpenOptions::new().write(true).create_new(true)
                .mode(0o600).custom_flags(libc::O_NOFOLLOW).open(output)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            let parent = Path::new(output).parent()
                .filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            File::open(parent)?.sync_all()?;
            println!("Object restored to a new file.");
        }
        _ => return Err(
            "Usage: cubefs create <new-image> <bytes> | check <image> | put <image> <file> | get <image> <id> <new-output>".into()
        ),
    }
    Ok(())
}
