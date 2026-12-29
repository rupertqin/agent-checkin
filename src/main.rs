fn main() {
    agent_checkin::log::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(agent_checkin::run_cli(&args));
}
