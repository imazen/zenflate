pub fn smoke_test() -> bool {
    cfg!(debug_assertions) || std::env::var_os("ZENFLATE_BENCH_SMOKE").is_some()
}
