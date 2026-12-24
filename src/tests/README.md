# Test Infrastructure

## Run

``` shell
cargo test
```

## Debugging Simple Tests

Failed simple tests can be debugged using:

``` shell
DEBUG_FUSE=1 cargo test -- --nocapture
```

Then, the fuse is kept open if a test fails. The path
of the lower and the mount are printed to the shell due to `--nocapture`.