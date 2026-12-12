#!/usr/bin/env python3
"""Compare audited zrun shell behavior with Bash and Zsh."""
import argparse
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

SHARED = {
    "brace-list": """printf '<%s>' {a,b}""",
    "brace-range": """printf '<%s>' x{01..03}""",
    "parameter-length": """x=hello; printf '%s' "${#x}" """,
    "parameter-substring": """x=hello; printf '%s' "${x:1:2}" """,
    "parameter-replace": """x=banana; printf '%s' "${x//a/X}" """,
    "parameter-suffix-replace": """v=a.txt.tag.tag; printf '<%s>' "${v/%.tx?/X}" "${v/%.ta?/Y}" "${v/%.*tag/Z}" """,
    "parameter-assign-default": """printf '%s:' "${v:=x}"; printf '%s' "$v" """,
    "parameter-alternative": """v=x; printf '%s' "${v:+yes}" """,
    "parameter-prefix-trim": """v=foo/bar; printf '%s' "${v##*/}" """,
    "quoted-suffix-pattern": """v=a.b; printf '%s' "${v%".*"}" """,
    "quoted-empty": """printf '<%s>' x ""$(true)""",
    "parameter-glob": """touch a.txt; p='*.txt'; printf '<%s>' $p""",
    "special-star": """set -- one two; printf '%s' "$*" """,
    "array-update": """a=(one two); a[1]=new; printf '<%s>' "${a[@]}" """,
    "array-append": """a=(one); a+=(two); printf '<%s>' "${a[@]}" """,
    "array-length": """a=(one two); printf '%s' "${#a[@]}" """,
    "arithmetic-dollar": """x=3; printf '%s' "$(($x+1))" """,
    "arithmetic-index-side-effect": """a=(4 9 3); i=1; ((a[i++] += 2)); printf '%s:' "$i"; printf '<%s>' "${a[@]}" """,
    "function-command-type": """f() { :; }; type f >/dev/null""",
    "function-unset": """f() { printf present; }; unset -f f; f 2>/dev/null""",
    "local-inherit": """x=outer; f() { local x; printf '<%s>' "$x"; }; f""",
    "conditional-regex": """[[ abc123 =~ [0-9]+ ]] && printf match""",
    "conditional-var": """v=; [[ -v v ]] && printf set""",
    "pipe-stderr": """printf error >&2 |& cat""",
    "here-fd0": "cat 0<<EOF\nhello\nEOF",
    "inline-comments": "printf '%s' one # test",
    "line-continuation": "printf '%s' foo\\\nbar",
    "substitution-case": """printf '%s' "$(case a in a) printf yes;; esac)" """,
    "substitution-pipeline-stdin": """printf hi | printf '<%s>' "$(cat)" """,
    "substitution-stderr": """printf '<%s>' "$(printf err >&2)" """,
    "command-not-found": "missing_audit_binary",
    "cd-trailing-dot": """mkdir a; cd ./a; printf '%s' "${PWD##*/}" """,
    "trap-signal": "trap ':' INT; printf done",
    "jobs": "sleep 0.1 & jobs | wc -l; wait",
    "bare case with multiple arms": """printf '%s' "$(case y in x) printf no;; y) printf yes;; esac)" """,
    "bare case in an unquoted substitution": """printf '%s' $(case y in y) printf yes;; esac)""",
    "signal trap is executed": """trap 'printf caught' USR1; kill -USR1 "$$"; printf ':done'""",
    "signal trap reset restores default": """trap 'printf caught' USR1; trap - USR1; kill -USR1 "$$"; printf ':done'""",
    "backslash in an unquoted parameter": r"""v='a\b'; printf '%s' $v""",
}

DIALECT_CASES = {
    "bash": {
        "regex capture groups": """[[ abc123 =~ ([a-z]+)([0-9]+) ]]; printf '<%s>' "${BASH_REMATCH[@]}" """,
        "wait-next": """(exit 7) & wait -n; printf '%s' "$?" """,
        "printf-v": """printf -v v '%s' hi; printf '%s' "$v" """,
        "read-array": """read -a a <<< 'one two'; printf '<%s>' "${a[@]}" """,
    },
    "zsh": {
        "nonomatch": """printf '<%s>' no_audit_match_*""",
        "parameter-uppercase": """v=hello; printf '%s' "${(U)v}" """,
        "parameter-join": """a=(one two); printf '%s' "${(j.:.)a}" """,
        "repeat": "repeat 2 do printf x; done",
        "always": "{ printf a; } always { printf b; }",
        "repeat embedded in command list": """printf before; repeat 2 do printf x; done; printf after""",
        "repeat simple command": """repeat 3 printf x""",
        "always embedded in command list": """printf before; { printf x; } always { printf y; }; printf after""",
        "literal braces and always argument": """printf '<%s>' { foo } always { bar }""",
        "always on function return": """f() { { return 7; } always { printf cleanup; }; }; f; printf ':%s' "$?" """,
        "parameter flags inside surrounding text": """v=foo; printf '%s' "left:${(U)v}:right" """,
        "nonomatch aborts script": """printf '<%s>' no_audit_match_*; printf bad""",
        "nonomatch option preserves literals": """setopt NONOMATCH; printf '<%s>' no_audit_match_*""",
        "extended-glob-mid": "setopt extended_glob; [[ x123y = x[0-9]##y ]] && printf yes",
    },
}

REFERENCES = {
    "bash": ("/usr/bin/bash", "--noprofile", "--norc"),
    "zsh": ("/usr/bin/zsh", "-f"),
}


def run(argv, body, mode=None):
    with tempfile.TemporaryDirectory(prefix="zrun-shell-audit-") as root:
        env = dict(
            PATH="/usr/bin:/bin", HOME=root, ZDOTDIR=root, LC_ALL="C",
            ZRUN_NO_RC="1", ZRUN_SHELL="/missing/backend",
        )
        if mode:
            env["ZRUN_DIALECT"] = mode
        try:
            result = subprocess.run(
                [*argv, "-c", body, "fixture"], cwd=root, env=env,
                stdin=subprocess.DEVNULL, capture_output=True, timeout=3,
            )
        except subprocess.TimeoutExpired:
            return None
        return result.returncode, result.stdout, result.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("zrun", type=lambda path: str(Path(path).resolve()))
    parser.add_argument("--require-native", action="store_true")
    args = parser.parse_args()
    cases = [
        (dialect, name, body)
        for dialect, specific in DIALECT_CASES.items()
        for name, body in (SHARED | specific).items()
    ]

    def compare(case):
        dialect, name, body = case
        reference = run(REFERENCES[dialect], body)
        native = run([args.zrun], body, dialect)
        return dialect, name, reference, native

    matches = 0
    with ThreadPoolExecutor(max_workers=6) as pool:
        for mode, name, reference, native in pool.map(compare, cases):
            if reference is not None and reference == native:
                matches += 1
            else:
                print(f"{mode} {name}\n  {reference!r}\n  {native!r}")
    print(f"native: {matches}/{len(cases)} matched")
    return int(args.require_native and matches != len(cases))


if __name__ == "__main__":
    raise SystemExit(main())
