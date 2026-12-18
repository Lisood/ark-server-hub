from pathlib import Path
p = Path(__file__).with_name("probe.rs")
s = p.read_text(encoding="utf-8")
s = s.replace('''    fn CertEnumCertificatesInStore''', '''    fn CertOpenStore(prov: usize, enc: u32, h: usize, flags: u32, para: *const u16) -> usize;
    fn CertAddEncodedCertificateToStore(store: usize, enc: u32, der: *const u8, len: u32, how: u32, out: usize) -> i32;
    fn CertEnumCertificatesInStore''', 1)
s = s.replace('''        "certs" =>''', '''        // certadd <machine store> <DER file>
        "certadd" => unsafe {
            let wide: Vec<u16> = a[2].encode_utf16().chain([0]).collect();
            let der = std::fs::read(&a[3]).unwrap();
            let store = CertOpenStore(10, 0, 0, 0x20000, wide.as_ptr());
            say(&format!("ADDED {}", CertAddEncodedCertificateToStore(store, 1, der.as_ptr(), der.len() as u32, 3, 0)));
        },
        "certs" =>''', 1)
p.write_text(s, encoding="utf-8", newline="\n")
