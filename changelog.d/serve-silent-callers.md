### Security

- Connections to `eg serve` that bring no token no longer stop it for the other callers. Each one
  ends after 10 seconds, at most 128 are open at once, and a server with no open files left
  waits before it accepts again, in place of filling its log.
