# Changelog

<!-- bureaucrate goes here -->

## [v0.5.2] 2027-01-02

### Dependencies

- Updated `remowt-ui-prompt` to 0.3.6

## [v0.5.1] 2027-01-02

### Added features

- Shell sessions that outlive the agent

### Dependencies

- Updated `remowt-compositor` to 0.2.9
- Updated `remowt-endpoints` to 0.4.1
- Updated `remowt-link-shared` to 0.5.1
- Updated `remowt-plugin` to 0.2.10
- Updated `remowt-ui-prompt` to 0.3.5

## [v0.5.0] 2027-01-01

### Breaking changes

- Shells with a cleared environment

### Added features

- Shells with a cleared environment

### Bugfixes

- Let programs clean up when their shell is closed

### Dependencies

- Updated `remowt-compositor` to 0.2.8
- Updated `remowt-endpoints` to 0.4.0
- Updated `remowt-link-shared` to 0.5.0
- Updated `remowt-plugin` to 0.2.9
- Updated `remowt-ui-prompt` to 0.3.4

## [v0.4.0] 2027-01-01

### Breaking changes

- Session & elevation

### Added features

- Send the icons of windows

### Bugfixes

- Use a system bus that comes up after the first process

### Other changes

- refactor: Session & elevation

### Dependencies

- Updated `remowt-compositor` to 0.2.7
- Updated `remowt-endpoints` to 0.3.0
- Updated `remowt-link-shared` to 0.4.0
- Updated `remowt-plugin` to 0.2.8
- Updated `remowt-ui-prompt` to 0.3.3

## [v0.3.2] 2026-12-30

### Bugfixes

- Keep sockets out of TMPDIR

  Path might be too long
- Close iroh endpoints before they are dropped

### Dependencies

- Updated `remowt-compositor` to 0.2.6
- Updated `remowt-endpoints` to 0.2.7
- Updated `remowt-link-shared` to 0.3.1
- Updated `remowt-plugin` to 0.2.7
- Updated `remowt-ui-prompt` to 0.3.2

## [v0.3.1] 2026-12-30

### Other changes

- build: Update dependencies

### Dependencies

- Updated `remowt-endpoints` to 0.2.6
- Updated `remowt-plugin` to 0.2.6
- Updated `remowt-polkit-shared` to 0.2.5
- Updated `remowt-ui-prompt` to 0.3.1

## [v0.3.0] 2026-12-29

### Breaking changes

- Prompt id

### Added features

- Own session
- Prompt id
- Animated prompt field
- Askpass shows choices and user names

### Bugfixes

- Show prompts whole before they are confirmed

### Dependencies

- Updated `remowt-compositor` to 0.2.5
- Updated `remowt-endpoints` to 0.2.5
- Updated `remowt-link-shared` to 0.3.0
- Updated `remowt-plugin` to 0.2.5
- Updated `remowt-ui-prompt` to 0.3.0

## [v0.2.4] 2026-12-26

### Added features

- Shared windows
- Window decorations

### Dependencies

- Updated `remowt-compositor` to 0.2.4
- Updated `remowt-endpoints` to 0.2.4
- Updated `remowt-link-shared` to 0.2.4
- Updated `remowt-plugin` to 0.2.4
- Updated `remowt-ui-prompt` to 0.2.4

## [v0.2.3] 2026-12-26

### Bugfixes

- Session bus without /etc/dbus-1

## [v0.2.2] 2026-12-26

### Added features

- Compositor sessions

### Dependencies

- Updated `remowt-compositor` to 0.2.2
- Updated `remowt-endpoints` to 0.2.2
- Updated `remowt-link-shared` to 0.2.2
- Updated `remowt-plugin` to 0.2.2
- Updated `remowt-ui-prompt` to 0.2.2
