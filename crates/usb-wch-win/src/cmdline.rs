//! en: One command line out of a program and its arguments, as the C runtime takes it apart.
//! ja: プログラムと引数から、C ランタイムの分け方に合う 1 本のコマンド行を作る。

/// `args` quoted where they need it and joined by spaces.
pub fn join<'a>(args: impl IntoIterator<Item = &'a str>) -> String {
    let mut line = String::new();
    for a in args {
        if !line.is_empty() {
            line.push(' ');
        }
        if !a.is_empty() && !a.contains([' ', '\t', '"']) {
            line.push_str(a);
            continue;
        }
        line.push('"');
        // Backslashes count only before a quote, where each is doubled.
        let mut backslashes = 0;
        for c in a.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    line.extend(std::iter::repeat_n('\\', backslashes + 1));
                    backslashes = 0;
                }
                _ => backslashes = 0,
            }
            line.push(c);
        }
        line.extend(std::iter::repeat_n('\\', backslashes));
        line.push('"');
    }
    line
}

#[cfg(test)]
mod tests {
    use super::join;

    #[test]
    fn arguments_are_quoted_as_the_c_runtime_reads_them() {
        assert_eq!(join(["a", "b"]), "a b");
        assert_eq!(join([r"C:\x\y.exe", "--probe"]), r"C:\x\y.exe --probe");
        assert_eq!(join([r"C:\a b\y.exe", ""]), r#""C:\a b\y.exe" """#);
        assert_eq!(join([r"a b\"]), r#""a b\\""#);
        assert_eq!(join([r#"a"b"#]), r#""a\"b""#);
        assert_eq!(join([r#"a\"b"#]), r#""a\\\"b""#);
    }
}
