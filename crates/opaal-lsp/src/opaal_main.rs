#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    opaal_lsp::server::run_stdio()
}
