fn main() {
    for name in ["workbuddy", "doubaowork", "dsh", "custom"] {
        let t = std::time::Instant::now();
        let r = vibebar_lib::extra_usage::debug_scan(name);
        println!("{name}: events={} total={} sessions={} in {:?}", r.0, r.1, r.2, t.elapsed());
    }
}
