#!/usr/bin/env python3
"""Compare selected shell behavior against Bash in clean, separate directories."""

import argparse
import subprocess
import tempfile
from pathlib import Path


CASES = {
    "quoted arguments": """printf '<%s>\\n' "$0" "$@" """,
    "arithmetic": """n=7; printf '%s\\n' "$((n * 3 + 2))" """,
    "pipeline": """printf 'abc\\n' | tr a-z A-Z""",
    "pipefail": """set -o pipefail; false | true; printf '%s\\n' "$?" """,
    "errexit": """set -e; false; printf 'unexpected\\n'""",
    "errexit conditional chain": """set -e; false && printf bad; false || printf recovered; printf alive""",
    "errexit final conditional command": """set -e; true && false; printf bad""",
    "errexit tested eval": """set -e; eval 'false; printf reached' && printf ok""",
    "errexit after disabling": """set -o errexit; set +e; false; printf alive""",
    "errexit with pipefail": """set -eo pipefail; false | true; printf bad""",
    "pipefail rightmost failure": """set -o pipefail; sh -c 'exit 19' | false | true; printf '%s' "$?" """,
    "pipeline status after disabling pipefail": """set -o pipefail; set +o pipefail; false | true; printf '%s' "$?" """,
    "negated pipeline": """set -o pipefail; ! false | true; printf '%s' "$?" """,
    "errexit negated command": """set -e; ! true; printf alive""",
    "errexit double negation": """set -e; ! ! false; printf alive""",
    "nounset": """set -u; printf '<%s>\\n' "$UNSET_PROBE" """,
    "nounset aborts the list": """set -u; printf '%s' "$UNSET_PROBE" || printf bad; printf bad""",
    "nounset distinguishes empty and unset": """set -o nounset; v=; printf '<%s>' "$v"; set +u; printf '<%s>' "$UNSET_PROBE" """,
    "nounset failure is local to a pipeline stage": """set -uo pipefail; printf '%s' "$UNSET_PROBE" | true; printf '%s' "$?" """,
    "nounset defaults and literal suffix": """set -u; v=; x=a.txt; printf '%s:%s:%s:%s' "${v-fallback}" "${v:-fallback}" "${UNSET_PROBE-fallback}" "${x%%.txt}" """,
    "nounset line number": """set -u
printf '%s' "$UNSET_PROBE" """,
    "function": """f() { local x=inside; printf '%s:%s\\n' "$x" "$1"; }; x=outside; f item; printf '%s\\n' "$x" """,
    "for loop": """for x in a b; do printf '%s\\n' "$x"; done""",
    "conditional": """if false; then printf bad; else printf good; fi""",
    "substitution": """v=$(printf 'two words\\n\\n'); printf '<%s>\\n' "$v" """,
    "nested substitution and isolated state": """value=outer; printf '<%s><%s>' "$(value=inner; printf '%s)' "$(printf '%s' "$value")")" "$value" """,
    "substitution status": """printf '<%s><%s>' "$(exit 7)" "$?"; value=$(exit 9); printf '<%s>' "$?" """,
    "substitution field splitting": """IFS=:; printf '<%s>' pre$(printf 'a::b:')post "$(true)" """,
    "substitution in export": """export VALUE=$(printf 'two words'); printf '<%s>' "$VALUE" """,
    "substitution backticks": """printf '<%s>' "`printf legacy`" """,
    "subshell isolation": """x=before; (x=after; printf '%s\\n' "$x"); printf '%s\\n' "$x" """,
    "heredoc": """name=world; cat <<EOF\nhello $name\nEOF\n""",
    "redirect and fd duplication": """{ printf a; printf b >&2; } >out 2>&1; cat out""",
    "array": """x=(a 'b c'); printf '<%s>\\n' "${x[@]}" """,
    "test bracket": """[[ 'two words' == two* ]] && printf yes""",
    "process substitution": """cat <(printf hello)""",
    "trap": """trap 'printf cleanup' EXIT; exit 3""",
    "nullglob": """shopt -s nullglob; for x in no-pair-*; do printf '%s' "$x"; done""",
    "case": """case 'two words' in two*) printf yes;; *) printf no;; esac""",
    "parameter defaults and trim": """x=abc.txt; printf '%s:%s' "${x%.txt}" "${missing:-fallback}" """,
    "command status and short circuit": """false && printf bad; true || printf bad; exit 37""",
    "background wait": """(exit 7) & wait "$!"; printf '%s' "$?" """,
    "multiline function and return": """f() {
        local value=inner
        if true; then printf '<%s>' "$value"; return 7; fi
        printf bad
    }
    value=outer; f; printf ':%s:%s' "$?" "$value" """,
    "multiline substitution and heredoc": """value=hello
printf '<%s>' "$(cat <<EOF
$value some "quotes"
EOF
)"
""",
    "nested default substitution": """value=yes; printf '<%s>' "${value:-$(echo bad >&2)}" "${missing:-$(printf 'two words')}" """,
    "subshell in command substitution": """printf '<%s>' "$( (printf one); printf two )" """,
    "arithmetic loop and assignment": """for ((i=0; i<3; i++)); do printf "%s" "$i"; done; printf ':%s:%s' "$((i++))" "$i" """,
    "lexical glob quoting": """touch 'a*1.txt' abc.txt .hidden.txt; printf '<%s>' 'a*'?.txt *.txt""",
    "pattern suffix removal and quoted pattern": """value=a.b.c; printf '<%s>' "${value%.*}" "${value%%.*}"; [[ 'two words' == two* && 'two words' != "two*" ]] && printf yes""",
    "process substitution for input redirection": """cat < <(printf 'hello\\n')""",
    "process substitution for output redirection": """printf hello > >(cat)""",
    "unquoted parameter splitting": """v='one two'; printf '<%s>' $v "$v" """,
}
def run(command, script, env):
    with tempfile.TemporaryDirectory(prefix="zrun-bash-compat-") as root:
        result = subprocess.run(
            [*command, "-c", script, "fixture", "a b", "c"],
            cwd=root,
            env=dict(env, HOME=root),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=5,
            check=False,
        )
    return result.returncode, result.stdout, result.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("zrun", type=lambda s: str(Path(s).resolve()))
    parser.add_argument("--bash", default="/usr/bin/bash")
    parser.add_argument("--require", choices=["native", "backend"],
                        help="Fail when the selected route differs from Bash")
    args = parser.parse_args()
    bash = str(Path(args.bash).resolve())
    bash_options = ["--noprofile", "--norc"]
    env = dict(PATH="/usr/bin:/bin", LC_ALL="C", ZRUN_NO_RC="1", ZRUN_SHELL=bash)
    modes = {
        "native": [args.zrun],
        "backend": [args.zrun, "--shell", *bash_options],
    }
    passes = dict.fromkeys(modes, 0)
    for name, script in CASES.items():
        reference = run([bash, *bash_options], script, env)
        for mode, command in modes.items():
            actual = run(command, script, env)
            if actual == reference:
                passes[mode] += 1
            else:
                print(f"{mode}: {name} differs")
                print(f"  Bash: {reference!r}")
                print(f"  zrun: {actual!r}")
    for mode, count in passes.items():
        print(f"{mode}: {count}/{len(CASES)} matched Bash")
    return int(args.require is not None and passes[args.require] != len(CASES))


if __name__ == "__main__":
    raise SystemExit(main())
