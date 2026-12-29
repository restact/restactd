#!/usr/bin/env bash
# Fail on a bare `wait` in a shell script (restactd#2022). A wait with no pid operand joins every background job
# of the shell, including one a suite leaked that still holds a pipe or a port, so the script hangs until the job
# step times out. Wait on the pids you started: `wait "$pid"`, `wait "${pids[@]}"`, `wait -n "$a" "$b"`. A
# `wait -n` with no pid is refused too: it returns when whichever job ends first, a leaked one included.
# A background job (`&`) inside `$(...)` is refused unless the same substitution waits on an explicit pid: the
# substitution does not return until every holder of its stdout has closed it.
# An empty array is a bare wait at runtime: `wait "${pids[@]}"` with no elements joins every job, which no lint can
# see, so guard it where the count can be zero (`[ "${#pids[@]}" -eq 0 ] || wait "${pids[@]}"`).
# Text the lint does not read: comments, heredoc bodies and quoted strings (a script that writes shell text for a
# test builds it with printf, and `trap 'wait' EXIT` goes unseen). It scans shell files only (not the Makefile or
# the workflows' YAML, which have no wait), and a `case` pattern's `)` can close a substitution early.
# Usage: scripts/ci/check-bare-wait.sh [FILE...]   (default: the tracked *.sh files, .claude excluded)
set -u
cd "$(dirname "$0")/../.." || exit 2
if [ $# -gt 0 ]; then files=("$@"); else
  mapfile -t files < <(git ls-files -- '*.sh' ':!.claude')
fi
[ ${#files[@]} -gt 0 ] || { echo "check-bare-wait: no files to scan" >&2; exit 2; }
out="$(perl - "${files[@]}" <<'PERL'
use strict; use warnings;

# Pass 1: keep only code. Comments, heredoc bodies and quoted text are dropped (a string becomes "" and keeps its
# $(...) substitutions, which are code); newlines stay, so line numbers carry over.
sub code_of {
  my ($t) = @_;
  my ($out, $i, $n) = ('', 0, length $t);
  my (@st, @dep, @hd) = ();
  my ($ar, $ar_str) = (0, 0);                         # paren depth inside $(( )) or (( )), where << is a shift
  @st = ('c'); @dep = (0);
  while ($i < $n) {
    my $ch = substr($t, $i, 1); my $top = $st[-1];
    if ($ch eq "\n") {
      $out .= "\n"; $i++;
      while (@hd) {                                   # skip the bodies of the heredocs this line opened
        my ($delim, $tabs) = @{ shift @hd };
        while ($i < $n) {
          my $e = index($t, "\n", $i); $e = $n if $e < 0;
          my $l = substr($t, $i, $e - $i); $i = $e < $n ? $e + 1 : $n; $out .= "\n";
          $l =~ s/^\t+// if $tabs;
          last if $l eq $delim;
        }
      }
      next;
    }
    if ($top eq 's') { if ($ch eq "'") { pop @st; $out .= "'" } $i++; next }
    if ($top eq 'a') { if ($ch eq '\\') { $i += 2; next } if ($ch eq "'") { pop @st; $out .= "'" } $i++; next }
    if ($top eq 'd') {
      if ($ch eq '\\') { $out .= "\n" if substr($t, $i + 1, 1) eq "\n"; $i += 2; next }
      if ($ch eq '"') { pop @st; pop @dep; $out .= '"'; $i++; next }
      if ($ch eq '$' && substr($t, $i, 3) eq '$((') { push @st, 'c'; push @dep, 0; ($ar, $ar_str) = (2, 1); $out .= '$(('; $i += 3; next }
      if ($ch eq '$' && substr($t, $i + 1, 1) eq '(') { push @st, 'c'; push @dep, 0; $out .= '$('; $i += 2; next }
      $i++; next;
    }
    # code
    if ($ar) {
      if ($ch eq '(') { $ar++ } elsif ($ch eq ')') { $ar-- }
      $out .= $ch; $i++;
      if (!$ar && $ar_str) { pop @st; pop @dep; $ar_str = 0 }   # the arithmetic opened inside a string
      next;
    }
    if (($ch eq '$' && substr($t, $i, 3) eq '$((') || ($ch eq '(' && substr($t, $i, 2) eq '((')) {
      my $w = $ch eq '$' ? 3 : 2; $out .= substr($t, $i, $w); $i += $w; $ar = 2; next;
    }
    if ($ch eq '\\') { my $nx = substr($t, $i + 1, 1); $out .= $nx eq "\n" ? "\\\n" : ' '; $i += 2; next }
    if ($ch eq "'") { push @st, 's'; push @dep, 0; $out .= "'"; $i++; next }
    if ($ch eq '$' && substr($t, $i + 1, 1) eq "'") { push @st, 'a'; push @dep, 0; $out .= "'"; $i += 2; next }
    if ($ch eq '"') { push @st, 'd'; push @dep, 0; $out .= '"'; $i++; next }
    if ($ch eq '#' && ($i == 0 || substr($t, $i - 1, 1) =~ /[\s;(&|]/)) { my $e = index($t, "\n", $i); $i = $e < 0 ? $n : $e; next }
    if ($ch eq '<' && substr($t, $i, 2) eq '<<' && substr($t, $i + 2, 1) ne '<' && ($i == 0 || substr($t, $i - 1, 1) ne '<')
        && substr($t, $i + 2) =~ /^(-?)[ \t]*((?:\\.|'[^']*'|"[^"]*"|[^\s;|&()<>'"\\])+)/) {
      my ($tabs, $delim) = ($1 ne '', $2); $delim =~ s/['"\\]//g;
      push @hd, [$delim, $tabs]; $out .= '<<'; $i += 2; next;
    }
    if (@st > 1) {                                    # a $( ... ) opened inside a string
      if ($ch eq '(') { $dep[-1]++ }
      elsif ($ch eq ')') { if ($dep[-1] == 0) { pop @st; pop @dep } else { $dep[-1]-- } }
    }
    $out .= $ch; $i++;
  }
  return $out;
}

# Pass 2: split the code into commands. A command is a wait when its first word is `wait`; it has an operand
# when something besides redirections and flags follows. Frames track the open $( ... ) and backticks.
sub scan {
  my ($code, $src) = @_;
  my %hit;
  my @fr;                                               # frame: [kind, first-bg-line, waited]
  my ($seg, $segline, $line) = ('', 1, 1);
  my $flush = sub {
    my $s = $seg; $seg = '';
    my $at = $segline;
    $s =~ s/^\s+//;
    1 while $s =~ s/^(?:then|do|else|elif|if|while|until|time|command|builtin|eval|!)(?:\s+|$)//;
    return unless $s =~ /^wait(?:\s+(.*))?$/s;
    my $args = defined $1 ? $1 : '';
    $args =~ s/\\\n/ /g;
    $args =~ s/\d*[<>]+\s*\S*//g;
    $args =~ s/(?:^|\s)-p\s+\S+//g;
    $args =~ s/(?:^|\s)-\S*//g;
    if ($args =~ /\S/) { $_->[2] = 1 for @fr }
    else { $hit{$at} = 1 }
  };
  (my $c = $code) =~ s/\|&/|/g;
  $c =~ s/\d*[<>]&(?:\d+|-)/ /g; $c =~ s/&>>?/>/g; $c =~ s/&&/;/g; $c =~ s/\|\|/;/g;
  my $n = length $c;
  for (my $i = 0; $i < $n; $i++) {
    my $ch = substr($c, $i, 1);
    if ($ch eq "\n") { if ($i > 0 && substr($c, $i - 1, 1) eq '\\') { $seg .= "\n" } else { $flush->(); $segline = $line + 1 } $line++; next }
    if ($ch eq '$' && substr($c, $i, 3) eq '$((') { $flush->(); push @fr, ['a', 0, 0], ['a', 0, 0]; $i += 2; next }
    if ($ch eq '(' && substr($c, $i, 2) eq '((') { $flush->(); push @fr, ['a', 0, 0], ['a', 0, 0]; $i += 1; next }
    if ($ch eq '$' && substr($c, $i, 2) eq '$(') { $flush->(); push @fr, ['s', 0, 0]; $i += 1; next }
    if ($ch eq '(') { $flush->(); push @fr, ['p', 0, 0]; next }
    if ($ch eq ')') {
      $flush->(); my $f = pop @fr;
      $hit{$f->[1]} = 1 if $f && $f->[0] eq 's' && $f->[1] && !$f->[2];
      next;
    }
    if ($ch eq '`') {
      $flush->();
      if (@fr && $fr[-1][0] eq 'b') { my $f = pop @fr; $hit{$f->[1]} = 1 if $f->[1] && !$f->[2] } else { push @fr, ['b', 0, 0] }
      next;
    }
    if ($ch eq '&') {
      $flush->();
      unless (grep { $_->[0] eq 'a' } @fr) { for my $f (@fr) { $f->[1] ||= $line if $f->[0] eq 's' || $f->[0] eq 'b' } }
      next;
    }
    if ($ch eq ';' || $ch eq '|' || $ch eq '{' || $ch eq '}') { $flush->(); next }
    $segline = $line if $seg eq '' && $ch !~ /\s/;
    $seg .= $ch;
  }
  $flush->();
  return map { "$_" } sort { $a <=> $b } keys %hit;
}

my $bad = 0;
for my $f (@ARGV) {
  open(my $fh, '<', $f) or do { print STDERR "check-bare-wait: cannot read $f\n"; exit 2 };
  my $text = do { local $/; <$fh> }; close $fh;
  my @src = split /\n/, $text, -1;
  for my $l (scan(code_of($text))) { print "$f:$l: ", ($src[$l - 1] // ''), "\n"; $bad = 1 }
}
exit($bad ? 3 : 0);
PERL
)"; rc=$?
[ "$rc" -eq 0 ] || [ "$rc" -eq 3 ] || exit 2
if [ -n "$out" ]; then
  printf '%s\n' "$out"
  echo "check-bare-wait: a wait with no pid, or a background job in \$(...) with no wait on its pid; wait on the pids you started (wait \"\$pid\")" >&2
  exit 1
fi
echo "check-bare-wait: clean"
