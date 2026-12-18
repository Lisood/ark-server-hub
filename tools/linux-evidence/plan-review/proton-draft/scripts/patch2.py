from pathlib import Path
p = Path(__file__).with_name("probe.rs")
s = p.read_text(encoding="utf-8")
s = s.replace('''unsafe extern "system" fn ctrl''', '''#[link(name = "crypt32")]
unsafe extern "system" {
    fn CertOpenSystemStoreW(prov: usize, name: *const u16) -> usize;
    fn CertEnumCertificatesInStore(store: usize, prev: usize) -> usize;
    fn CertGetNameStringW(cert: usize, kind: u32, flags: u32, para: usize, out: *mut u16, len: u32) -> u32;
}
unsafe extern "system" fn ctrl''', 1)
s = s.replace('''        "crash" =>''', '''        "certs" => unsafe {
            for name in ["ROOT", "CA"] {
                let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
                let store = CertOpenSystemStoreW(0, wide.as_ptr());
                let (mut cert, mut n, mut amazon) = (0, 0, vec![]);
                loop {
                    cert = CertEnumCertificatesInStore(store, cert);
                    if cert == 0 {
                        break;
                    }
                    n += 1;
                    let mut text = [0u16; 200];
                    let len = CertGetNameStringW(cert, 4, 0, 0, text.as_mut_ptr(), 200);
                    let text = String::from_utf16_lossy(&text[..len.max(1) as usize - 1]);
                    if text.contains("Amazon") || text.contains("Starfield") {
                        amazon.push(text);
                    }
                }
                say(&format!("CERTS {name} {n} {amazon:?}"));
            }
        },
        "crash" =>''', 1)
p.write_text(s, encoding="utf-8", newline="\n")
