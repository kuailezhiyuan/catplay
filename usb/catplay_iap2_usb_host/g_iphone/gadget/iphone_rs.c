// SPDX-License-Identifier: GPL-2.0
#include <linux/device.h>
#include <linux/err.h>
#include <linux/fs.h>
#include <linux/fs_struct.h>
#include <linux/platform_device.h>
#include <linux/slab.h>
#include <linux/string.h>

#include "iphone_rs.h"

struct iphone_rs_sysfs {
	struct iphone_rs rs;
	struct path root;
	char role_path[256];
	enum usb_role cached_role;
};

static int iphone_rs_resolve_name(const char *udc_name, const char *rs_name,
				  char *out, size_t out_size)
{
	const char *resolved = NULL;
	int ret;

	if (rs_name && rs_name[0]) {
		resolved = rs_name;
	} else if (!udc_name || !udc_name[0]) {
		return -ENODEV;
	} else if (!strcmp(udc_name, "2184200.usb")) {
		resolved = "ci_hdrc.1";
	} else if (!strncmp(udc_name, "musb-hdrc.", 10)) {
		struct device *dev = bus_find_device_by_name(&platform_bus_type,
							     NULL, udc_name);
		if (dev) {
			if (dev->parent) {
				ret = strscpy(out, dev_name(dev->parent), out_size);
				put_device(dev);
				return ret < 0 ? -ENAMETOOLONG : 0;
			}
			put_device(dev);
		}
		/* Fallback for V821 if the UDC platform device was not found. */
		if (!strcmp(udc_name, "musb-hdrc.1.auto"))
			resolved = "44100000.usb";
		else
			resolved = udc_name;
	} else {
		resolved = udc_name;
	}

	ret = strscpy(out, resolved, out_size);
	return ret < 0 ? -ENAMETOOLONG : 0;
}

static int iphone_rs_sysfs_set_role(struct iphone_rs *rs, enum usb_role role)
{
	struct iphone_rs_sysfs *sysfs = container_of(rs, struct iphone_rs_sysfs, rs);
	struct file *file;
	const char *role_str;
	size_t role_len;
	ssize_t written;
	loff_t pos = 0;

	switch (role) {
	case USB_ROLE_HOST:
		role_str = "host";
		break;
	case USB_ROLE_DEVICE:
		role_str = "device";
		break;
	default:
		return -EINVAL;
	}
	if (sysfs->cached_role == role)
		return 0;

	file = file_open_root(&sysfs->root, sysfs->role_path + 1, O_WRONLY, 0);
	if (IS_ERR(file)) {
		pr_warn("iPhone: cannot open role switch %s: %ld\n",
			sysfs->role_path, PTR_ERR(file));
		return PTR_ERR(file);
	}
	role_len = strlen(role_str);
	written = kernel_write(file, role_str, role_len, &pos);
	filp_close(file, NULL);
	if (written < 0)
		return written;
	if (written != role_len)
		return -EIO;

	sysfs->cached_role = role;
	pr_info("iPhone: setting usb role: %s -> %s\n", sysfs->role_path, role_str);
	return 0;
}

static const struct iphone_rs_ops iphone_rs_sysfs_ops = {
	.set_role = iphone_rs_sysfs_set_role,
};

struct iphone_rs *iphone_rs_sysfs_create(const char *udc_name, const char *rs_name)
{
	struct iphone_rs_sysfs *sysfs;
	char resolved[128];
	int len;
	int ret;

	if (!current->fs)
		return ERR_PTR(-ENODEV);
	ret = iphone_rs_resolve_name(udc_name, rs_name, resolved, sizeof(resolved));
	if (ret)
		return ERR_PTR(ret);
	sysfs = kzalloc(sizeof(*sysfs), GFP_KERNEL);
	if (!sysfs)
		return ERR_PTR(-ENOMEM);
	len = snprintf(sysfs->role_path, sizeof(sysfs->role_path),
		       "/sys/class/usb_role/%s-role-switch/role",
		       resolved);
	if (len < 0 || len >= sizeof(sysfs->role_path)) {
		kfree(sysfs);
		return ERR_PTR(-ENAMETOOLONG);
	}
	pr_info("iPhone: resolved role switch path %s (udc=%s rs_name=%s)\n",
		sysfs->role_path, udc_name ? udc_name : "",
		rs_name ? rs_name : "");
	get_fs_root(current->fs, &sysfs->root);
	sysfs->cached_role = USB_ROLE_NONE;
	sysfs->rs.ops = &iphone_rs_sysfs_ops;
	return &sysfs->rs;
}

void iphone_rs_sysfs_destroy(struct iphone_rs *rs)
{
	struct iphone_rs_sysfs *sysfs;

	if (!rs)
		return;
	sysfs = container_of(rs, struct iphone_rs_sysfs, rs);
	path_put(&sysfs->root);
	kfree(sysfs);
}
