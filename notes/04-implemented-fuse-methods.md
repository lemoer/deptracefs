# Current State of Implemented Fuse Methods

## Implemented

- lookup()
- readdir()
- create()
- unlink()
- open()
- read()
- write()
- getattr()
- setattr()
- release()
- mkdir()
- link()
- rename()
- rmdir()

## Not implemented yet

- readlink()
- mknod()
- symlink()
- flush()
- fsync()
- fsyncdir()
- access()
- getlk()
- setlk()
- flock()


## Left out

- forget()
    - Costs us additional memory and disk storage, since FDs are kept open...
- batch_forget()
    - same.
- statx()
- opendir()
    - should be implemented later to reuse dir fd
- releasedir()
    - correspondingly...
- readdirplus()
    - Can be implemented to reduce calls & improve perf.
- statfs()
    - Statistics in df -h are not so important. Null size = default.
- setxattr()
    - Leave out first
    - OpenWrt should build without it
    - (if SELinux is not enabled)
- getxattr()
    - same.
- removexattr()
    - same.
- bmap()
    - Mapping files to physical block numbers is not necessary for openwrt builds.
- ioctl()
    - Should not be necessary during OpenWrt build.
- poll()
    - Should not be necessary during OpenWrt build.
- fallocate()
    - Allocating space aforehead is only perf relevant.
- lseek()
    - Sparse files are not so important for us, so we leave it out.
- copy_file_range()
    - Might improve performance, since copy is possible "without" going through kernel.
- tmpfile()
    - Creates a temporary name in a dir without filename.
    - Most likely not necessary for OpenWrt build.
- syncfs()
    - Syncs the entire FS to disk.
    - Would have to be passed to all lower fs.
    - Most likely not necessary for OpenWrt build.