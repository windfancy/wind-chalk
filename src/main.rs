//! `wind-chalk` 二进制入口：解析参数 → 交给 [`wind_chalk::run`]。

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match wind_chalk::run(&args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("错误: {error:#}");
            std::process::ExitCode::from(1)
        }
    }
}
