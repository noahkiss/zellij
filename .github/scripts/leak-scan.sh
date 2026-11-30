#!/usr/bin/env bash
# Fails when a change ADDS a local-context leak: a home directory path, a private (RFC1918) or
# Tailscale CGNAT IPv4 address (the 100.64/10 block), a `*.ts.net` name, or a term on the
# private deny list.
#
# Only added lines are scanned, so content already in the tree (upstream's own fixtures) never
# fails a change that does not touch it. A commit range also scans each commit's message, under
# the path `commit-message/<sha>`.
#
# Usage:
#   leak-scan.sh <base> <head>     scan what <head> adds over <base> (two commits)
#   leak-scan.sh --diff <file>     scan a unified diff ('-' reads stdin)
#
# The allowlist (default: leak-scan-allowlist.txt beside this script, override with
# LEAK_SCAN_ALLOWLIST) holds one Perl regex per line, matched against `<path>:<match>`. A hit that
# matches any of them is let through. Blank lines and lines starting with '#' are ignored.
#
# The deny list holds private terms this public repo must not name. It comes from the
# LEAK_SCAN_DENY variable (the list's text, for CI's secret) or the file LEAK_SCAN_DENY_FILE. One
# rule per line, `<name><TAB><extended regex>`; blank lines and lines starting with '#' are
# ignored. A hit prints `<path>:<line>: deny[<n>]`, where n counts rules from 1. It never prints
# the match or the name, because CI logs are public. The allowlist does not apply to deny hits.
# With LEAK_SCAN_REQUIRE_DENY=1, a missing or empty list is an error (exit 2), never a pass.
#
# Exit status: 0 clean, 1 a leak was found, 2 usage, git or deny-list error. A git failure never
# passes.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
allowlist="${LEAK_SCAN_ALLOWLIST:-$here/leak-scan-allowlist.txt}"

usage() {
    sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//' >&2
    exit 2
}

work="$(mktemp -d "${TMPDIR:-/tmp}/leak-scan.XXXXXX")"
trap 'rm -rf "$work"' EXIT

if [[ $# -eq 2 && $1 == --diff ]]; then
    if [[ $2 == - ]]; then
        diff_input=/dev/stdin
    else
        diff_input=$2
    fi
elif [[ $# -eq 2 ]]; then
    for rev in "$1" "$2"; do
        if ! git rev-parse --quiet --verify "$rev^{commit}" >/dev/null; then
            echo "leak-scan: not a commit here: $rev (is the checkout deep enough?)" >&2
            exit 2
        fi
    done
    # Into files, not a pipe: a git failure must fail the scan, never feed it empty input.
    diff_input="$work/input.diff"
    if ! git diff --no-color --no-ext-diff -U0 --no-renames "$1" "$2" -- >"$diff_input"; then
        echo "leak-scan: git diff $1 $2 failed" >&2
        exit 2
    fi
    # Each commit message in the range, as an added file named commit-message/<sha>.
    if ! commits="$(git rev-list --reverse "$1..$2")"; then
        echo "leak-scan: git rev-list $1..$2 failed (is the checkout deep enough?)" >&2
        exit 2
    fi
    for sha in $commits; do
        if ! git log -1 --format=%B "$sha" >"$work/message"; then
            echo "leak-scan: cannot read the message of $sha" >&2
            exit 2
        fi
        lines=$(wc -l <"$work/message")
        {
            echo "diff --git a/commit-message/$sha b/commit-message/$sha"
            echo "--- a/commit-message/$sha"
            echo "+++ b/commit-message/$sha"
            echo "@@ -0,0 +1,$lines @@"
            sed 's/^/+/' "$work/message"
        } >>"$diff_input"
    done
else
    usage
fi

# The deny list reaches perl through the environment only, never argv or a file in the tree.
deny="${LEAK_SCAN_DENY:-}"
if [[ -z $deny && -n ${LEAK_SCAN_DENY_FILE:-} ]]; then
    if ! deny="$(cat -- "$LEAK_SCAN_DENY_FILE")"; then
        echo "leak-scan: cannot read the deny list file" >&2
        exit 2
    fi
fi
if [[ ${LEAK_SCAN_REQUIRE_DENY:-} == 1 ]] && ! grep -Eqv '^[[:space:]]*(#|$)' <<<"$deny"; then
    echo "leak-scan: the deny list is required and missing or empty; refusing to scan less" >&2
    exit 2
fi

LEAK_SCAN_DENY="$deny" ALLOWLIST="$allowlist" perl -e '
    use strict;
    use warnings;

    my @allow;
    if (open(my $fh, "<", $ENV{ALLOWLIST})) {
        while (my $line = <$fh>) {
            chomp $line;
            next if $line =~ /^\s*(#|$)/;
            push @allow, qr/$line/;
        }
    }

    # Deny rules: compiled one by one, so a bad rule is reported by its number, never its text.
    my @deny;
    my $n = 0;
    for my $line (split /\n/, $ENV{LEAK_SCAN_DENY} // "") {
        next if $line =~ /^\s*(#|$)/;
        $n++;
        my (undef, $re) = split /\t/, $line, 2;
        my $qr = defined $re && length $re ? eval { qr/$re/ } : undef;
        if (!defined $qr) {
            print STDERR "leak-scan: deny rule $n is not <name><TAB><regex>, or does not compile\n";
            exit 2;
        }
        push @deny, [$n, $qr];
    }

    my $octet = qr/(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)/;
    my @rules = (
        # A home directory with a name: followed by a slash, or ending the path (end of line, a
        # quote, a space, a colon).
        ["home path", qr{(?:/home/[A-Za-z_]|/Users/[A-Za-z0-9_])[A-Za-z0-9_.-]*(?:/|(?=["\x27`\s:]|$))}],
        ["private IPv4 address", qr{(?<![\d.])(?:10\.$octet|172\.(?:1[6-9]|2\d|3[01])|192\.168)\.$octet\.$octet(?![\d.])}],
        ["Tailscale CGNAT address", qr{(?<![\d.])100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.$octet\.$octet(?![\d.])}],
        ["tailnet name", qr{(?<![A-Za-z0-9.-])[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.ts\.net\b}],
    );

    # A file header is "--- a/..." then "+++ b/...". Outside a hunk only; inside one, a line
    # that starts with "+++" is an added line whose text starts with "++".
    my ($path, $line_no, $hits, $in_hunk, $prev) = ("", 0, 0, 0, "");
    my $deny_hits = 0;
    while (my $line = <STDIN>) {
        my $was = $prev;
        $prev = $line;
        if ($line =~ /^diff /) {
            $in_hunk = 0;
            next;
        }
        if (!$in_hunk && $was =~ /^--- / && $line =~ m{^\+\+\+ (?:b/)?(.*?)\s*$}) {
            $path = $1;
            next;
        }
        if ($line =~ /^@@ -\S+ \+(\d+)/) {
            $line_no = $1;
            $in_hunk = 1;
            next;
        }
        next unless $in_hunk;
        if ($line =~ /^\+/) {
            my $text = substr($line, 1);
            chomp $text;
            # A cheap test first: most lines hold no fixed part of any rule.
            if ($text =~ m{/home/|/Users/|\.ts\.net|(?:10|172|192|100)\.\d}) {
            for my $rule (@rules) {
                my ($kind, $re) = @$rule;
                while ($text =~ /($re)/g) {
                    my $match = $1;
                    my $key = "$path:$match";
                    next if grep { $key =~ $_ } @allow;
                    print "$path:$line_no: $kind: $match\n";
                    $hits++;
                }
            }
            }
            # Deny rules skip the prefilter: a private term shares no fixed part with it.
            for my $rule (@deny) {
                my ($index, $re) = @$rule;
                if ($text =~ $re) {
                    print "$path:$line_no: deny[$index]\n";
                    $hits++;
                    $deny_hits++;
                }
            }
            $line_no++;
        }
    }
    if ($hits) {
        print STDERR "leak-scan: $hits added line match(es) look like local context. Replace "
            . "each with a placeholder, or add a regex to the allowlist if it is a known "
            . "upstream fixture.\n";
        print STDERR "leak-scan: a deny[<n>] hit names a private term; remove it. The allowlist "
            . "does not apply.\n" if $deny_hits;
        exit 1;
    }
    exit 0;
' <"$diff_input"
