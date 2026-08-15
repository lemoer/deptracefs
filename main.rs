

fn main() {
    let args = Args::parse();
    env_logger::init();

    let mut cfg = args.common_args.config();
    cfg.mount_options
        .extend([MountOption::RO, MountOption::FSName("hello".to_string())]);
    let fs = HelloFS {
        reads_per_thread: (0..args.common_args.n_threads)
            .map(|_| AtomicU64::new(0))
            .collect(),
        next_thread_index: AtomicUsize::new(0),
    };
    fuser::mount(fs, &args.common_args.mount_point, &cfg).unwrap();
}