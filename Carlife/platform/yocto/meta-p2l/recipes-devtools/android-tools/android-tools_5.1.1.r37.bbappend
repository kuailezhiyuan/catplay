# Only adbd is needed on the target; the P2L manager owns configfs setup.
TOOLS:p2l:class-target = "adbd"
DEPENDS:remove:p2l:class-target = "openssl"
RDEPENDS:${PN}-adbd:remove:p2l = "${PN}-conf"
SYSTEMD_AUTO_ENABLE:${PN}-adbd:p2l = "disable"
FILESEXTRAPATHS:prepend := "${THISDIR}/files:"
SRC_URI:append:p2l = " file://0001-adbd-retain-FunctionFS-control-on-reconnect.patch;patchdir=system/core"

# OE's adbd.mk links -lcrypto even though adb_auth_client.c calls mincrypt's
# RSA_verify (different signature from OpenSSL). Link the in-tree libmincrypt
# instead so adbd works with ro.adb.secure=1 and drops the 2.5 MiB libcrypto3.
python p2l_adbd_use_mincrypt() {
    from pathlib import Path

    mk = Path(d.getVar('UNPACKDIR')) / d.getVar('BPN') / 'adbd.mk'
    text = mk.read_text()
    if 'libmincrypt.a' in text:
        return
    old_libs = 'LIBS += liblog.a libfs_mgr.a libcutils.a libselinux.a libext4_utils.a -lpthread -lbsd -lpcre -lresolv -lcrypto'
    new_libs = 'LIBS += liblog.a libfs_mgr.a libcutils.a libselinux.a libext4_utils.a libmincrypt.a -lpthread -lbsd -lpcre -lresolv'
    old_dep = 'adbd: liblog.a libfs_mgr.a libcutils.a libselinux.a libext4_utils.a $(adbd_OBJS)'
    new_dep = 'adbd: liblog.a libfs_mgr.a libcutils.a libselinux.a libext4_utils.a libmincrypt.a $(adbd_OBJS)'
    if old_libs not in text or old_dep not in text:
        bb.fatal('Unexpected adbd.mk layout in android-tools; cannot switch -lcrypto to libmincrypt.a')
    extra = (
        '\nVPATH += $(SRCDIR)/system/core/libmincrypt\n'
        'libmincrypt_SRC_FILES += rsa.c sha.c sha256.c\n'
        'libmincrypt_OBJS := $(libmincrypt_SRC_FILES:.c=.o)\n'
        'libmincrypt.a: $(libmincrypt_OBJS)\n'
        '\t$(AR) rcs $@ $(libmincrypt_OBJS)\n'
    )
    text = text.replace(old_libs, new_libs, 1).replace(old_dep, new_dep, 1) + extra
    mk.write_text(text)
}
do_compile[prefuncs] += "${@'p2l_adbd_use_mincrypt' if 'p2l' in d.getVar('OVERRIDES').split(':') and bb.data.inherits_class('native', d) == False and bb.data.inherits_class('nativesdk', d) == False else ''}"
