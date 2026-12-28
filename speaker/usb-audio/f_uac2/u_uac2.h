/*
 * u_uac2.h
 *
 * Utility definitions for UAC2 function
 *
 * Copyright (c) 2014 Samsung Electronics Co., Ltd.
 *		http://www.samsung.com
 *
 * Author: Andrzej Pietrasiewicz <andrzej.p@samsung.com>
 *
 * This program is free software; you can redistribute it and/or modify
 * it under the terms of the GNU General Public License version 2 as
 * published by the Free Software Foundation.
 */

#ifndef U_UAC2_H
#define U_UAC2_H

#include <linux/usb/composite.h>

#define UAC2_DEF_PCHMASK 0x3
#define UAC2_DEF_PSRATE 48000
#define UAC2_DEF_PSSIZE 2
#define UAC2_DEF_CCHMASK 0x3
#define UAC2_DEF_CSRATE 48000
#define UAC2_DEF_CSSIZE 2
#define UAC2_DEF_REQ_NUM 2
#define UAC2_DEF_P_VOLUME_MIN (-25600)
#define UAC2_DEF_P_VOLUME_MAX 0
#define UAC2_DEF_P_VOLUME_RES 256
#define UAC2_DEF_C_VOLUME_MIN (-25600)
#define UAC2_DEF_C_VOLUME_MAX 0
#define UAC2_DEF_C_VOLUME_RES 256

struct f_uac2_opts {
	struct usb_function_instance	func_inst;
	/* Vendor 4.9.61 kernel has an extra 8-byte field in
	 * struct usb_function_instance before set_inst_name/free_func_inst.
	 * This slot lands on vendor's free_func_inst offset (0xb0).
	 */
	void (*vendor_free_func_inst)(struct usb_function_instance *inst);
	int				p_chmask;
	int				p_srate;
	int				p_ssize;
	int				c_chmask;
	int				c_srate;
	int				c_ssize;
	bool				p_mute_present;
	bool				p_volume_present;
	s16				p_volume_min;
	s16				p_volume_max;
	s16				p_volume_res;
	bool				c_mute_present;
	bool				c_volume_present;
	s16				c_volume_min;
	s16				c_volume_max;
	s16				c_volume_res;
	int				req_number;
	bool				c_stream_state;
	bool				bound;

	struct mutex			lock;
	int				refcnt;
};

#endif
