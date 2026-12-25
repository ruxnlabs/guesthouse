// SPDX-License-Identifier: GPL-2.0
/*
 * Guesthouse-Bus v1.0 paravirtual input driver (guesthouse_input.ko).
 *
 * Consumes fixed 16-byte binary input events directly from the Normal
 * Write-Back cacheable BAR 4 SPSC ring (offset 0, 64 KiB) in hardirq
 * context on MSI-X vector 4, injecting keyboard, relative mouse, and
 * direct absolute tablet events straight into the Linux input subsystem.
 */

#include <linux/auxiliary_bus.h>
#include <linux/bitops.h>
#include <linux/compiler.h>
#include <linux/device.h>
#include <linux/errno.h>
#include <linux/input.h>
#include <linux/interrupt.h>
#include <linux/kernel.h>
#include <linux/log2.h>
#include <linux/minmax.h>
#include <linux/module.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/string.h>
#include <linux/types.h>
#include <linux/workqueue.h>
#include <asm/barrier.h>

#include "guesthouse_bus.h"

#define GH_INPUT_MAX_WHEEL_STEP  64
#define GH_INPUT_HI_RES_PER_STEP 120
#define GH_INPUT_MAX_WHEEL_HI_RES \
	(GH_INPUT_MAX_WHEEL_STEP * GH_INPUT_HI_RES_PER_STEP)
#define GH_INPUT_MAX_IRQ_PASSES  16u
#define GH_INPUT_MAX_IRQ_EVENTS  4096u

struct gh_input_dev {
	struct device *dev;
	struct gh_bus_dev *bus;
	struct gh_ring_hdr *hdr;
	const struct gh_input_event *entries;

	u32 capacity;
	u32 mask;
	u64 tail;

	int irq;
	s32 wheel_rem_v;
	s32 wheel_rem_h;
	bool active_mouse;
	bool dirty_kbd;
	bool dirty_mouse;
	bool dirty_tablet;
	bool removing;

	struct input_dev *kbd;
	struct input_dev *mouse;
	struct input_dev *tablet;

	spinlock_t drain_lock;
	struct work_struct drain_work;
};

static inline u32 *gh_input_svc_u32(struct gh_ring_hdr *hdr, u32 off)
{
	return (u32 *)(hdr->svc_state + off);
}

static void gh_input_sync_dirty(struct gh_input_dev *ki)
{
	if (ki->dirty_kbd) {
		input_sync(ki->kbd);
		ki->dirty_kbd = false;
	}
	if (ki->dirty_mouse) {
		input_sync(ki->mouse);
		ki->dirty_mouse = false;
	}
	if (ki->dirty_tablet) {
		input_sync(ki->tablet);
		ki->dirty_tablet = false;
	}
}

static void gh_input_report_wheel(struct gh_input_dev *ki,
				    struct input_dev *ptr,
				    bool horiz, s32 notches)
{
	if (!notches)
		return;

	notches = clamp_t(s32, notches, -GH_INPUT_MAX_WHEEL_STEP,
			  GH_INPUT_MAX_WHEEL_STEP);
	if (horiz) {
		ki->wheel_rem_h = 0;
		input_report_rel(ptr, REL_HWHEEL, notches);
		input_report_rel(ptr, REL_HWHEEL_HI_RES,
				 notches * GH_INPUT_HI_RES_PER_STEP);
	} else {
		ki->wheel_rem_v = 0;
		input_report_rel(ptr, REL_WHEEL, notches);
		input_report_rel(ptr, REL_WHEEL_HI_RES,
				 notches * GH_INPUT_HI_RES_PER_STEP);
	}
}

static void gh_input_report_wheel_hi_res(struct gh_input_dev *ki,
					 struct input_dev *ptr,
					 bool horiz, s32 delta)
{
	s32 *rem = horiz ? &ki->wheel_rem_h : &ki->wheel_rem_v;
	s32 steps;

	if (!delta)
		return;

	delta = clamp_t(s32, delta, -GH_INPUT_MAX_WHEEL_HI_RES,
			GH_INPUT_MAX_WHEEL_HI_RES);

	if ((*rem > 0 && delta < 0) || (*rem < 0 && delta > 0))
		*rem = 0;

	input_report_rel(ptr, horiz ? REL_HWHEEL_HI_RES : REL_WHEEL_HI_RES,
			 delta);

	*rem += delta;
	steps = *rem / GH_INPUT_HI_RES_PER_STEP;
	if (steps) {
		*rem -= steps * GH_INPUT_HI_RES_PER_STEP;
		input_report_rel(ptr, horiz ? REL_HWHEEL : REL_WHEEL, steps);
	}
}

static void gh_input_dispatch_event(struct gh_input_dev *ki,
				      const struct gh_input_event *ev)
{
	struct input_dev *ptr;
	bool *dirty_ptr;

	switch (ev->kind) {
	case GH_INPUT_KIND_NOP:
		return;

	case GH_INPUT_KIND_KEY:
		if (ev->code == 0 || ev->code > KEY_MAX)
			return;
		input_report_key(ki->kbd, ev->code, ev->value != 0);
		ki->dirty_kbd = true;
		if (ev->flags & GH_INPUT_FLAG_SYNC) {
			input_sync(ki->kbd);
			ki->dirty_kbd = false;
		}
		return;

	case GH_INPUT_KIND_BTN:
		ptr = ki->active_mouse ? ki->mouse : ki->tablet;
		dirty_ptr = ki->active_mouse ? &ki->dirty_mouse : &ki->dirty_tablet;

		switch (ev->code) {
		case GH_INPUT_BTN_LEFT:
			input_report_key(ptr, BTN_LEFT, ev->value != 0);
			*dirty_ptr = true;
			break;
		case GH_INPUT_BTN_MIDDLE:
			input_report_key(ptr, BTN_MIDDLE, ev->value != 0);
			*dirty_ptr = true;
			break;
		case GH_INPUT_BTN_RIGHT:
			input_report_key(ptr, BTN_RIGHT, ev->value != 0);
			*dirty_ptr = true;
			break;
		case GH_INPUT_BTN_WHEEL_UP:
			if (ev->value != 0) {
				gh_input_report_wheel(ki, ptr, false, 1);
				*dirty_ptr = true;
			}
			break;
		case GH_INPUT_BTN_WHEEL_DOWN:
			if (ev->value != 0) {
				gh_input_report_wheel(ki, ptr, false, -1);
				*dirty_ptr = true;
			}
			break;
		case GH_INPUT_BTN_SIDE:
			input_report_key(ptr, BTN_SIDE, ev->value != 0);
			*dirty_ptr = true;
			break;
		case GH_INPUT_BTN_EXTRA:
			input_report_key(ptr, BTN_EXTRA, ev->value != 0);
			*dirty_ptr = true;
			break;
		case GH_INPUT_BTN_WHEEL_LEFT:
			if (ev->value != 0) {
				gh_input_report_wheel(ki, ptr, true, -1);
				*dirty_ptr = true;
			}
			break;
		case GH_INPUT_BTN_WHEEL_RIGHT:
			if (ev->value != 0) {
				gh_input_report_wheel(ki, ptr, true, 1);
				*dirty_ptr = true;
			}
			break;
		default:
			return;
		}
		if ((ev->flags & GH_INPUT_FLAG_SYNC) && *dirty_ptr) {
			input_sync(ptr);
			*dirty_ptr = false;
		}
		return;

	case GH_INPUT_KIND_REL:
		if (ev->code == GH_INPUT_AXIS_X)
			input_report_rel(ki->mouse, REL_X, ev->value);
		else if (ev->code == GH_INPUT_AXIS_Y)
			input_report_rel(ki->mouse, REL_Y, ev->value);
		else
			return;
		ki->dirty_mouse = true;
		if (ev->flags & GH_INPUT_FLAG_SYNC) {
			input_sync(ki->mouse);
			ki->dirty_mouse = false;
		}
		return;

	case GH_INPUT_KIND_ABS: {
		s32 pos = clamp_t(s32, ev->value,
				  GH_INPUT_ABS_MIN,
				  GH_INPUT_ABS_MAX);

		if (ev->code == GH_INPUT_AXIS_X)
			input_report_abs(ki->tablet, ABS_X, pos);
		else if (ev->code == GH_INPUT_AXIS_Y)
			input_report_abs(ki->tablet, ABS_Y, pos);
		else
			return;
		ki->dirty_tablet = true;
		if (ev->flags & GH_INPUT_FLAG_SYNC) {
			input_sync(ki->tablet);
			ki->dirty_tablet = false;
		}
		return;
	}

	case GH_INPUT_KIND_WHEEL:
		if (ev->code != GH_INPUT_WHEEL_VERTICAL &&
		    ev->code != GH_INPUT_WHEEL_HORIZONTAL)
			return;
		ptr = ki->active_mouse ? ki->mouse : ki->tablet;
		dirty_ptr = ki->active_mouse ? &ki->dirty_mouse : &ki->dirty_tablet;
		gh_input_report_wheel(ki, ptr,
					ev->code == GH_INPUT_WHEEL_HORIZONTAL,
					ev->value);
		*dirty_ptr = true;
		if (ev->flags & GH_INPUT_FLAG_SYNC) {
			input_sync(ptr);
			*dirty_ptr = false;
		}
		return;

	case GH_INPUT_KIND_WHEEL_HI_RES:
		if (ev->code != GH_INPUT_WHEEL_VERTICAL &&
		    ev->code != GH_INPUT_WHEEL_HORIZONTAL)
			return;
		if (!ev->value)
			return;
		ptr = ki->active_mouse ? ki->mouse : ki->tablet;
		dirty_ptr = ki->active_mouse ? &ki->dirty_mouse : &ki->dirty_tablet;
		gh_input_report_wheel_hi_res(ki, ptr,
					     ev->code == GH_INPUT_WHEEL_HORIZONTAL,
					     ev->value);
		*dirty_ptr = true;
		if (ev->flags & GH_INPUT_FLAG_SYNC) {
			input_sync(ptr);
			*dirty_ptr = false;
		}
		return;

	case GH_INPUT_KIND_POINTER_TARGET:
		if (ki->dirty_mouse) {
			input_sync(ki->mouse);
			ki->dirty_mouse = false;
		}
		if (ki->dirty_tablet) {
			input_sync(ki->tablet);
			ki->dirty_tablet = false;
		}
		if (ev->code == GH_INPUT_POINTER_TABLET ||
		    ev->code == GH_INPUT_POINTER_MOUSE) {
			ki->active_mouse = (ev->code == GH_INPUT_POINTER_MOUSE);
			ki->wheel_rem_v = 0;
			ki->wheel_rem_h = 0;
			smp_store_release(gh_input_svc_u32(ki->hdr,
							   GH_INPUT_SVC_STATE_ACTIVE_PTR_OFF),
					  ev->code);
		}
		return;

	case GH_INPUT_KIND_SYNC:
		gh_input_sync_dirty(ki);
		return;

	case GH_INPUT_KIND_REL_XY:
		input_report_rel(ki->mouse, REL_X, (s32)ev->code);
		input_report_rel(ki->mouse, REL_Y, ev->value);
		ki->dirty_mouse = true;
		if (ev->flags & GH_INPUT_FLAG_SYNC) {
			input_sync(ki->mouse);
			ki->dirty_mouse = false;
		}
		return;

	case GH_INPUT_KIND_ABS_XY:
		input_report_abs(ki->tablet, ABS_X,
				 clamp_t(s32, (s32)ev->code,
					 GH_INPUT_ABS_MIN,
					 GH_INPUT_ABS_MAX));
		input_report_abs(ki->tablet, ABS_Y,
				 clamp_t(s32, ev->value,
					 GH_INPUT_ABS_MIN,
					 GH_INPUT_ABS_MAX));
		ki->dirty_tablet = true;
		if (ev->flags & GH_INPUT_FLAG_SYNC) {
			input_sync(ki->tablet);
			ki->dirty_tablet = false;
		}
		return;

	default:
		return;
	}
}

/*
 * Drains queued events from BAR 4 into Linux input devices, updates tail
 * with release semantics, re-arms irq_state with a full Dekker barrier,
 * and loops if more events arrived during the re-arm window.
 */
static void gh_input_drain(struct gh_input_dev *ki)
{
	struct gh_ring_hdr *hdr = ki->hdr;
	unsigned long flags;
	u32 total = 0;
	u32 pass;
	bool need_work = false;

	spin_lock_irqsave(&ki->drain_lock, flags);
	if (unlikely(READ_ONCE(ki->removing))) {
		spin_unlock_irqrestore(&ki->drain_lock, flags);
		return;
	}

	for (pass = 0; pass < GH_INPUT_MAX_IRQ_PASSES; pass++) {
		u64 head = smp_load_acquire(&hdr->head);
		u64 avail = head - ki->tail;
		u32 batch = 0;

		if (unlikely(avail > (u64)ki->capacity)) {
			dev_warn_ratelimited(ki->dev,
					     "ring desync (head=%llu tail=%llu cap=%u); resyncing\n",
					     head, ki->tail, ki->capacity);
			ki->tail = head;
			ki->wheel_rem_v = 0;
			ki->wheel_rem_h = 0;
			smp_store_release(&hdr->tail, ki->tail);
			avail = 0;
		}

		while (avail > 0 && total < GH_INPUT_MAX_IRQ_EVENTS) {
			struct gh_input_event ev;
			u32 slot = (u32)(ki->tail & (u64)ki->mask);

			memcpy(&ev, &ki->entries[slot], sizeof(ev));
			ki->tail++;
			avail--;
			batch++;
			total++;

			gh_input_dispatch_event(ki, &ev);
		}

		if (batch > 0) {
			smp_store_release(&hdr->tail, ki->tail);
			WRITE_ONCE(hdr->cons_batches,
				   READ_ONCE(hdr->cons_batches) + 1);
		}

		if (total >= GH_INPUT_MAX_IRQ_EVENTS) {
			need_work = true;
			break;
		}

		/* Re-arm MSI-X coalescing and Dekker re-check head */
		WRITE_ONCE(hdr->irq_state, GH_IRQ_ARMED);
		smp_mb();

		if (smp_load_acquire(&hdr->head) == ki->tail)
			break;
	}

	if (pass == GH_INPUT_MAX_IRQ_PASSES)
		need_work = true;

	spin_unlock_irqrestore(&ki->drain_lock, flags);

	if (unlikely(need_work && !READ_ONCE(ki->removing)))
		schedule_work(&ki->drain_work);
}

static void gh_input_drain_work(struct work_struct *work)
{
	struct gh_input_dev *ki =
		container_of(work, struct gh_input_dev, drain_work);

	gh_input_drain(ki);
}

static irqreturn_t gh_input_irq(int irq, void *data)
{
	struct gh_input_dev *ki = data;

	gh_input_drain(ki);
	return IRQ_HANDLED;
}

static void gh_input_on_epoch(void *ctx, u32 new_epoch)
{
	struct gh_input_dev *ki = ctx;
	unsigned long flags;
	u64 head, hdr_tail;

	spin_lock_irqsave(&ki->drain_lock, flags);
	if (!READ_ONCE(ki->removing)) {
		head = smp_load_acquire(&ki->hdr->head);
		hdr_tail = READ_ONCE(ki->hdr->tail);
		if (head - ki->tail > (u64)ki->capacity || hdr_tail != ki->tail)
			ki->tail = (head - hdr_tail <= (u64)ki->capacity) ? hdr_tail : head;
		ki->wheel_rem_v = 0;
		ki->wheel_rem_h = 0;
		WRITE_ONCE(ki->hdr->epoch, new_epoch);
	}
	spin_unlock_irqrestore(&ki->drain_lock, flags);

	gh_input_drain(ki);
}

static int gh_input_register_devices(struct gh_input_dev *ki)
{
	struct input_dev *kbd, *mouse, *tablet;
	unsigned int code;
	int ret;

	/* Keyboard */
	kbd = devm_input_allocate_device(ki->dev);
	if (!kbd)
		return -ENOMEM;

	kbd->name = "Guesthouse Bus Keyboard";
	kbd->phys = "guesthouse_bus/input0";
	kbd->id.bustype = BUS_VIRTUAL;
	kbd->id.vendor = GH_BUS_PCI_VENDOR;
	kbd->id.product = 0x0001;
	kbd->id.version = 0x0001;

	__set_bit(EV_KEY, kbd->evbit);
	__set_bit(EV_REP, kbd->evbit);
	/* Standard keyboard keys (1..255, covering META/SYSRQ/VOLUME*) */
	for (code = 1; code < BTN_MISC; code++)
		__set_bit(code, kbd->keybit);
	/* Extended keyboard keys, excluding BTN_* ranges so udev classifies as keyboard */
	for (code = KEY_OK; code < BTN_DPAD_UP; code++)
		__set_bit(code, kbd->keybit);
	for (code = BTN_DPAD_RIGHT + 1; code < BTN_TRIGGER_HAPPY1; code++)
		__set_bit(code, kbd->keybit);

	ret = input_register_device(kbd);
	if (ret)
		return ret;
	ki->kbd = kbd;

	/* Relative Mouse */
	mouse = devm_input_allocate_device(ki->dev);
	if (!mouse)
		return -ENOMEM;

	mouse->name = "Guesthouse Bus Mouse";
	mouse->phys = "guesthouse_bus/input1";
	mouse->id.bustype = BUS_VIRTUAL;
	mouse->id.vendor = GH_BUS_PCI_VENDOR;
	mouse->id.product = 0x0002;
	mouse->id.version = 0x0001;

	__set_bit(EV_KEY, mouse->evbit);
	__set_bit(BTN_LEFT, mouse->keybit);
	__set_bit(BTN_RIGHT, mouse->keybit);
	__set_bit(BTN_MIDDLE, mouse->keybit);
	__set_bit(BTN_SIDE, mouse->keybit);
	__set_bit(BTN_EXTRA, mouse->keybit);

	__set_bit(EV_REL, mouse->evbit);
	__set_bit(REL_X, mouse->relbit);
	__set_bit(REL_Y, mouse->relbit);
	__set_bit(REL_WHEEL, mouse->relbit);
	__set_bit(REL_HWHEEL, mouse->relbit);
	__set_bit(REL_WHEEL_HI_RES, mouse->relbit);
	__set_bit(REL_HWHEEL_HI_RES, mouse->relbit);

	ret = input_register_device(mouse);
	if (ret)
		return ret;
	ki->mouse = mouse;

	/* Absolute Direct Tablet (matching virtio-tablet) */
	tablet = devm_input_allocate_device(ki->dev);
	if (!tablet)
		return -ENOMEM;

	tablet->name = "Guesthouse Bus Tablet";
	tablet->phys = "guesthouse_bus/input2";
	tablet->id.bustype = BUS_VIRTUAL;
	tablet->id.vendor = GH_BUS_PCI_VENDOR;
	tablet->id.product = 0x0003;
	tablet->id.version = 0x0001;

	__set_bit(EV_KEY, tablet->evbit);
	__set_bit(BTN_LEFT, tablet->keybit);
	__set_bit(BTN_RIGHT, tablet->keybit);
	__set_bit(BTN_MIDDLE, tablet->keybit);
	__set_bit(BTN_SIDE, tablet->keybit);
	__set_bit(BTN_EXTRA, tablet->keybit);

	__set_bit(EV_ABS, tablet->evbit);
	input_set_abs_params(tablet, ABS_X, GH_INPUT_ABS_MIN,
			     GH_INPUT_ABS_MAX, 0, 0);
	input_set_abs_params(tablet, ABS_Y, GH_INPUT_ABS_MIN,
			     GH_INPUT_ABS_MAX, 0, 0);

	__set_bit(EV_REL, tablet->evbit);
	__set_bit(REL_WHEEL, tablet->relbit);
	__set_bit(REL_HWHEEL, tablet->relbit);
	__set_bit(REL_WHEEL_HI_RES, tablet->relbit);
	__set_bit(REL_HWHEEL_HI_RES, tablet->relbit);

	__set_bit(INPUT_PROP_DIRECT, tablet->propbit);

	ret = input_register_device(tablet);
	if (ret)
		return ret;
	ki->tablet = tablet;

	return 0;
}

static int gh_input_probe(struct auxiliary_device *auxdev,
			    const struct auxiliary_device_id *id)
{
	struct gh_bus_aux_dev *kaux = to_gh_bus_aux_dev(auxdev);
	struct gh_bus_dev *bus = kaux->bus;
	struct device *dev = &auxdev->dev;
	struct gh_input_dev *ki;
	struct gh_ring_hdr *hdr;
	u32 magic, version, svc_id, cap, entry_size, desc_off, msix_idx;
	u64 head, tail;
	int ret, irq;

	hdr = gh_bus_bar4_va(bus, GH_BUS_BAR4_INPUT_OFFSET,
			       GH_BUS_BAR4_INPUT_SIZE);
	if (!hdr) {
		dev_err(dev, "BAR 4 input slice (%#llx+%#llx) unavailable\n",
			GH_BUS_BAR4_INPUT_OFFSET, GH_BUS_BAR4_INPUT_SIZE);
		return -ENODEV;
	}

	magic = smp_load_acquire(&hdr->magic);
	version = READ_ONCE(hdr->version);
	svc_id = READ_ONCE(hdr->service_id);
	cap = READ_ONCE(hdr->capacity);
	entry_size = READ_ONCE(hdr->entry_size);
	desc_off = READ_ONCE(hdr->desc_offset);

	if (magic != GH_BUS_RING_MAGIC ||
	    version != GH_BUS_RING_VERSION ||
	    svc_id != GH_BUS_SVC_INPUT ||
	    entry_size != GH_INPUT_SLICE_ENTRY_SIZE ||
	    cap != GH_INPUT_SLICE_CAPACITY ||
	    desc_off != GH_INPUT_SLICE_DESC_OFFSET ||
	    !is_power_of_2(cap) ||
	    (u64)desc_off + (u64)cap * (u64)entry_size > GH_BUS_BAR4_INPUT_SIZE) {
		dev_err(dev,
			"invalid input ring hdr: magic=%#x ver=%u svc=%u cap=%u entry=%u desc_off=%u\n",
			magic, version, svc_id, cap, entry_size, desc_off);
		return -EINVAL;
	}

	msix_idx = kaux->desc.msix_count ? kaux->desc.msix_base : GH_BUS_MSIX_INPUT_BASE;
	irq = gh_bus_irq_vector(bus, msix_idx);
	if (irq < 0) {
		dev_err(dev, "failed to resolve MSI-X vector %u: %d\n", msix_idx, irq);
		return irq;
	}

	ki = devm_kzalloc(dev, sizeof(*ki), GFP_KERNEL);
	if (!ki)
		return -ENOMEM;

	ki->dev = dev;
	ki->bus = bus;
	ki->hdr = hdr;
	ki->entries = (const struct gh_input_event *)((const u8 *)hdr + desc_off);
	ki->capacity = cap;
	ki->mask = cap - 1u;
	ki->irq = irq;
	ki->wheel_rem_v = 0;
	ki->wheel_rem_h = 0;
	spin_lock_init(&ki->drain_lock);
	INIT_WORK(&ki->drain_work, gh_input_drain_work);
	auxiliary_set_drvdata(auxdev, ki);

	head = smp_load_acquire(&hdr->head);
	tail = READ_ONCE(hdr->tail);
	if (head - tail > (u64)cap) {
		tail = head;
		smp_store_release(&hdr->tail, tail);
	}
	ki->tail = tail;

	ret = gh_input_register_devices(ki);
	if (ret) {
		dev_err(dev, "failed to register input devices: %d\n", ret);
		return ret;
	}

	ret = gh_bus_register_epoch_cb(bus, GH_BUS_SVC_INPUT,
					 gh_input_on_epoch, ki);
	if (ret) {
		dev_err(dev, "failed to register epoch callback: %d\n", ret);
		return ret;
	}

	ret = request_irq(irq, gh_input_irq, 0, "guesthouse-bus-input", ki);
	if (ret) {
		dev_err(dev, "failed to request IRQ %d (msix %u): %d\n",
			irq, msix_idx, ret);
		gh_bus_unregister_epoch_cb(bus, GH_BUS_SVC_INPUT);
		return ret;
	}

	/* Advertise active keyboard/mouse/tablet capabilities in svc_state */
	smp_store_release(gh_input_svc_u32(hdr, GH_INPUT_SVC_STATE_CAPS_OFF),
			  GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET |
			  GH_INPUT_CAP_KBD | GH_INPUT_CAP_HI_RES_WHEEL);
	smp_store_release(gh_input_svc_u32(hdr, GH_INPUT_SVC_STATE_ACTIVE_PTR_OFF),
			  GH_INPUT_POINTER_TABLET);

	/* Arm IRQ coalescing and drain any pre-queued events */
	gh_input_drain(ki);

	dev_info(dev, "Guesthouse-Bus input ready (cap=%u, msix=%u, irq=%d)\n",
		 cap, msix_idx, irq);
	return 0;
}

static void gh_input_remove(struct auxiliary_device *auxdev)
{
	struct gh_input_dev *ki = auxiliary_get_drvdata(auxdev);

	if (!ki)
		return;

	WRITE_ONCE(ki->removing, true);
	WRITE_ONCE(ki->hdr->irq_state, GH_IRQ_FIRED);
	smp_mb();

	gh_bus_unregister_epoch_cb(ki->bus, GH_BUS_SVC_INPUT);
	free_irq(ki->irq, ki);
	cancel_work_sync(&ki->drain_work);
}

static const struct auxiliary_device_id gh_input_id_table[] = {
	{ .name = "guesthouse_bus.input" },
	{ }
};
MODULE_DEVICE_TABLE(auxiliary, gh_input_id_table);

static struct auxiliary_driver gh_input_driver = {
	.name     = "guesthouse_input",
	.id_table = gh_input_id_table,
	.probe    = gh_input_probe,
	.remove   = gh_input_remove,
};

module_auxiliary_driver(gh_input_driver);

MODULE_ALIAS("auxiliary:guesthouse_bus.input");
MODULE_ALIAS("kosm_input");
MODULE_DESCRIPTION("Guesthouse-Bus v1.0 paravirtual keyboard, mouse, and tablet driver");
MODULE_LICENSE("GPL");
