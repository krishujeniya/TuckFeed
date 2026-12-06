fn main() {
    let code = tuckfeed::ui::run_cli_with(std::env::args_os());
    std::process::exit(code);
}
