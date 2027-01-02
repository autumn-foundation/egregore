### Changed

- `eg query lock-order` runs 36% to 40% fewer instructions on tokio and bevy_ecs,
  and `eg query swapped-args` 14% fewer on bevy_ecs. The answers are the same.
