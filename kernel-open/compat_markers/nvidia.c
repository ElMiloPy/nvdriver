// SPDX-License-Identifier: Dual MIT/GPL
#include <linux/init.h>
#include <linux/module.h>

static int __init nv_rs_marker_nvidia_init(void) { return 0; }
static void __exit nv_rs_marker_nvidia_exit(void) {}

module_init(nv_rs_marker_nvidia_init);
module_exit(nv_rs_marker_nvidia_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver /sys/module/nvidia initstate compatibility marker");
MODULE_VERSION("0.2.0");
