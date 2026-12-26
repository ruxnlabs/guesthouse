/* SPDX-License-Identifier: GPL-2.0 */
/*
 * In-kernel API exported by guesthouse_bus.ko to auxiliary_driver service
 * children (guesthouse_input.ko, guesthouse_stream.ko, guesthouse_audio.ko,
 * guesthouse_fs.ko, and guesthouse_net.ko).
 */

#ifndef GUESTHOUSE_BUS_H
#define GUESTHOUSE_BUS_H

#include <linux/auxiliary_bus.h>
#include <linux/container_of.h>
#include <linux/types.h>

#include "guesthouse_bus_proto.h"

struct gh_bus_dev;

struct gh_bus_aux_dev {
	struct auxiliary_device auxdev;
	struct gh_bus_dev *bus;
	struct gh_svc_desc desc;
};

static inline struct gh_bus_aux_dev *
to_gh_bus_aux_dev(struct auxiliary_device *auxdev)
{
	return container_of(auxdev, struct gh_bus_aux_dev, auxdev);
}

void gh_bus_ring_doorbell(struct gh_bus_dev *bus, u32 svc_id,
			  u32 queue_id, u32 value);

void *gh_bus_bar4_va(struct gh_bus_dev *bus, u64 offset, u64 len);

int gh_bus_irq_vector(struct gh_bus_dev *bus, u32 msix_idx);

const struct gh_admin_page *gh_bus_admin_page(struct gh_bus_dev *bus);

int gh_bus_register_epoch_cb(struct gh_bus_dev *bus, u32 svc_id,
			     void (*cb)(void *ctx, u32 new_epoch), void *ctx);

void gh_bus_unregister_epoch_cb(struct gh_bus_dev *bus, u32 svc_id);

#endif /* GUESTHOUSE_BUS_H */
