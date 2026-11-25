// SPDX-License-Identifier: GPL-2.0-only

use kernel::error::Error;

macro_rules! compat_errno {
    ($name:ident, $constant:ident, $errno:literal) => {
        #[inline]
        pub(super) fn $name() -> Error {
            #[cfg(compressfs_linux_6_18)]
            return Error::from_errno($errno);
            #[cfg(not(compressfs_linux_6_18))]
            return kernel::error::code::$constant;
        }
    };
}

// The C bridge checks the Linux errno numbers when building against 6.18.
compat_errno!(enodata, ENODATA, -61);
compat_errno!(enotempty, ENOTEMPTY, -39);
compat_errno!(euclean, EUCLEAN, -117);
compat_errno!(eopnotsupp, EOPNOTSUPP, -95);
