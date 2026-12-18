from pathlib import Path
p = Path(__file__).with_name("probe.rs")
s = p.read_text(encoding="utf-8")
s = s.replace('''    println!("{s}");
    let _ = std::io::stdout().flush();
''', '''    println!("{s}");
    let _ = std::io::stdout().flush();
    // Proton does not pass its standard output on to a console program.
    if let Ok(path) = std::env::var("PROBE_OUT") {
        let _ = OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| writeln!(f, "{s}"));
    }
''').replace('    println!("CTRL {kind}");', '    say(&format!("CTRL {kind}"));')
p.write_text(s, encoding="utf-8", newline="\n")
