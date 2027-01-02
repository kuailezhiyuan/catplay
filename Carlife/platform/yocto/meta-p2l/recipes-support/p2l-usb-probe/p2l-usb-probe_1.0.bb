SUMMARY = "USB/ALSA host probe and g_iphone iAP2 EA diagnostic wrapper"
LICENSE = "GPL-2.0-only"
LIC_FILES_CHKSUM = "file://${COMMON_LICENSE_DIR}/GPL-2.0-only;md5=801f80980d171dd6425610833a22dbe6"
DEPENDS = "libusb1 alsa-lib"
FILESEXTRAPATHS:prepend := "${P2L_PLATFORM_DIR}/tools/p2l-usb-probe:"
SRC_URI = "file://usb_probe.c file://p2l-iphone-probe file://carlinkit-otalib"
S = "${UNPACKDIR}"

do_compile() {
    ${CC} ${CFLAGS} -std=c11 -Wall -Wextra -Werror ${S}/usb_probe.c -o p2l-usb-probe ${LDFLAGS} -lusb-1.0 -lasound -lm
}

do_install() {
    install -Dm 0755 ${B}/p2l-usb-probe ${D}${sbindir}/p2l-usb-probe
    install -Dm 0755 ${S}/p2l-iphone-probe ${D}${sbindir}/p2l-iphone-probe
    install -Dm 0755 ${S}/carlinkit-otalib ${D}${bindir}/carlinkit_otalib
}

RDEPENDS:${PN} = "catplay-g-iphone"
