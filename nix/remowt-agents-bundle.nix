{
  runCommandLocal,
  agents,
}:
runCommandLocal "remowt-agents" { } ''
  mkdir -p $out
  cp ${agents.x86_64}/bin/remowt-agent  $out/remowt-agent-x86_64
  cp ${agents.aarch64}/bin/remowt-agent $out/remowt-agent-aarch64
  cp ${agents.armv7l}/bin/remowt-agent  $out/remowt-agent-armv7l
  chmod +w $out/remowt-agent-*

  for arch in x86_64 aarch64 armv7l; do
    hash=$(sha256sum "$out/remowt-agent-$arch" | cut -d' ' -f1)
    printf '%s %s\n' "$arch" "$hash" >> $out/hashes
  done
''
