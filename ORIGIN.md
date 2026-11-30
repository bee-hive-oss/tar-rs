# Origin of `tests/gnu_tar_testsuite`

The files in `tests/gnu_tar_testsuite/` are the official GNU tar 1.35 Autotest suite (tests/*.at and the generated tests/testsuite script)
from GNU tar 1.35, copied from the official tarball and not
modified.

- Upstream package: GNU tar
- Version: 1.35
- Released: 18 July 2023
- Official download directory: <https://ftp.gnu.org/gnu/tar/>
- Tarball: <https://ftp.gnu.org/gnu/tar/tar-1.35.tar.xz>
- SHA-256: `4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16`
- License of the imported tests: GNU GPL version 3, same as the upstream
  package (see the upstream COPYING in the tarball).

The SHA-256 was computed from the official tarball downloaded from
ftp.gnu.org. `tests/run_gnu_testsuite.sh` runs this suite against this
project's `tar` binary. It does not modify the imported files.

236 AT_SETUP cases in 237 .at files. The generated tests/testsuite shell script is vendored so the suite can run without regenerating Autotest files.
