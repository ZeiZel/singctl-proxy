fn main() {
    std::process::exit(singctl::run_cli(std::env::args().skip(1).collect()));
}
