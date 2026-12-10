{
  settings.global.excludes = [
    "*.adoc"
    "*.md"
    "ts/**"
  ];

  programs.nixfmt.enable = true;
  programs.rustfmt.enable = true;
  programs.taplo.enable = true;
}
