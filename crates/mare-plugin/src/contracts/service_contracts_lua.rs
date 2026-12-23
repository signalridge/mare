use std::fmt::Write as _;

pub(crate) fn assemble(schema: &str, components: &str, parts: &[String]) -> String {
    let mut chunk =
        format!("local S = (function(...)\n{schema}\nend)()\nlocal C = {components}\nlocal contracts = {{}}\n");
    for part in parts {
        let _ = writeln!(
            chunk,
            "for name, contract in pairs((function(...)\n{part}\nend)(S, C)) do\n  assert(contracts[name] == nil, 'contract ' .. name .. ' is declared twice')\n  contracts[name] = contract\nend"
        );
    }
    chunk.push_str("return contracts\n");
    chunk
}
