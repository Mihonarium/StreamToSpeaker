//! The build notes name the Rust version the crate needs: someone who
//! follows them must not hit a build failure.

use std::path::Path;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn local_pictures(readme: &str) -> impl Iterator<Item = &str> {
    ["src=\"", "srcset=\""].into_iter().flat_map(move |attribute|
        readme.split(attribute).skip(1).filter_map(|s| s.split_once('"').map(|(path, _)| path))
    ).filter(|path| !path.contains("://"))
}

#[test]
fn the_volume_key_instructions_identify_the_output_the_keys_control() {
    let readme = read("../README.md").replace("\r\n", "\n").to_lowercase();
    let selected_apps = readme.split("\n\n").find(|p| p.starts_with("- **send only selected apps"));
    for paragraph in readme.split("\n\n").filter(|p| p.contains("volume keys")) {
        let scoped = ["default", "all sound", "selected apps"].iter().any(|word| paragraph.contains(word));
        assert!(scoped || selected_apps.is_some_and(|p| p.contains("volume keys")),
            "volume-key promise has no routing condition: {}", paragraph.lines().find(|l| l.contains("volume keys")).unwrap());
    }
}

#[test]
fn the_manual_player_example_explains_when_a_network_reader_can_connect() {
    use std::sync::{Arc, atomic::AtomicBool};
    use stream_to_speaker::{stream_gate::StreamGate, user_config::DEFAULT_LISTENING_MODE};
    let gate = StreamGate::new(DEFAULT_LISTENING_MODE, Arc::new(AtomicBool::new(true)), |_| false);
    let guide = read("README.md").replace("\r\n", "\n");
    for example in guide.split("\n\n").filter(|p| p.contains("--no-discovery") && p.contains("/stream.raw")) {
        let precondition = ["select a speaker", "speaker selected", "speaker is playing", "--player", "403"]
            .iter().any(|word| example.to_lowercase().contains(word));
        assert!(precondition || gate.allows("192.0.2.40".parse().unwrap()),
            "fresh settings refuse the external player in the /stream.raw example");
    }
}

#[test]
fn both_source_install_guides_cover_creating_a_missing_driver_device() {
    for (file, start, end) in [("../TECHNICAL.md", "## Building from source", "### Building the installer"),
        ("../driver/README.md", "## Installing (test machine)", "To uninstall:")] {
        let text = read(file);
        let guide = text.split_once(start).unwrap().1.split(end).next().unwrap().to_lowercase();
        if guide.contains("pnputil /add-driver") {
            assert!(["devcon install", "devcon.exe install", "install-driver.ps1", "run setup", "run the installer",
                "setupdi"].iter().any(|step| guide.contains(step)), "{file}: the fresh install only stages the INF");
        }
    }
}

#[test]
fn the_readme_picture_uses_the_current_kitchen_delay_control() {
    use sha2::{Digest, Sha256};
    use stream_to_speaker::model::{panel::{panel, About}, samples};
    let About::Delay(delay) = panel(&samples::named("kitchen-playing")).about else { panic!("missing delay controls") };
    if delay.rows.iter().any(|row| row.verb == "Remove") { return; }
    let readme = read("../README.md");
    // Fingerprints of just the painted "Remove" label in the two obsolete
    // screenshots. Changing a caption, metadata or window chrome cannot clear it.
    let old_labels = ["514c634fd7b239e1de1a5d25bc4b50b520e35be7985c5a9424deabfaa7ed62bf",
        "529838b668f0ec319e6a87f3e7b237b0cfc1314c077135adac605171ee2a4bdb"];
    for image in local_pictures(&readme).filter(|path| path.ends_with(".png")) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(image);
        let mut decoder = png::Decoder::new(std::fs::File::open(path).unwrap());
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut pixels).unwrap();
        let channels = info.color_type.samples();
        if info.width < 517 || info.height < 1197 || channels < 3 { continue; }
        let mut label = Sha256::new();
        for y in 1158..1197 {
            let row = &pixels[y * info.line_size..][415 * channels..517 * channels];
            for pixel in row.chunks_exact(channels) { label.update(&pixel[..3]); }
        }
        let digest = format!("{:x}", label.finalize());
        assert!(!old_labels.contains(&digest.as_str()), "{image} still labels the current Less delay control Remove");
    }
}

#[test]
fn the_apple_tv_setup_guide_names_what_the_app_remembers() {
    let readme = read("../README.md").replace("\r\n", "\n").to_lowercase();
    for paragraph in readme.split("\n\n").filter(|p| p.contains("apple tv") && p.contains("code")) {
        let words = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
        let code_and_password = words.contains("password") && words.contains("remembers both") && !words.contains("pairing");
        assert!(!code_and_password && !words.contains("remembers the code"),
            "the Apple TV instructions say the app remembers the displayed code");
    }
}

#[test]
fn the_installed_readmes_pictures_and_technical_guide_are_available() {
    let setup = read("../installer/StreamToSpeaker.iss");
    let files: Vec<_> = setup.lines().filter_map(|line| {
        let source = line.strip_prefix("Source: \"")?.split('"').next()?.rsplit('\\').next()?;
        let dest = line.split_once("DestDir: \"")?.1.split('"').next()?.replace('\\', "/");
        Some(format!("{dest}/{source}"))
    }).collect();
    if !files.iter().any(|p| p == "{app}/README.md") { return; }
    let readme = read("../README.md");
    let links = readme.split("](").skip(1).filter_map(|s| s.split_once(')')).map(|(url, _)| url.split('#').next().unwrap())
        .filter(|path| !path.is_empty() && !path.contains("://"));
    let mut missing = std::collections::BTreeSet::new();
    for target in local_pictures(&readme).chain(links) {
        let path = format!("{{app}}/{target}");
        let (folder, name) = path.rsplit_once('/').unwrap();
        let by_extension = name.rsplit_once('.').is_some_and(|(_, ext)| files.contains(&format!("{folder}/*.{ext}")));
        if !by_extension && ![path.clone(), format!("{folder}/*"), format!("{folder}/*.*")].iter().any(|p| files.contains(p)) {
            missing.insert(target);
        }
    }
    assert!(missing.is_empty(), "missing from the installed README's folder: {missing:?}");
}

#[test]
fn the_documented_rust_version_is_the_one_cargo_requires() {
    let manifest = read("Cargo.toml");
    let required = manifest
        .lines()
        .find_map(|l| l.strip_prefix("rust-version = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("Cargo.toml names a rust-version");
    for doc in ["../TECHNICAL.md", "README.md"] {
        let text = read(doc);
        let named: Vec<&str> = text
            .match_indices("Rust ")
            .filter_map(|(at, _)| text[at + 5..].split(|c: char| !(c.is_ascii_digit() || c == '.')).next())
            .filter(|v| v.contains('.') && v.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .collect();
        assert!(!named.is_empty(), "{doc} names no Rust version");
        for v in named {
            assert_eq!(v, required, "{doc} says Rust {v}, Cargo.toml requires {required}");
        }
    }
}
