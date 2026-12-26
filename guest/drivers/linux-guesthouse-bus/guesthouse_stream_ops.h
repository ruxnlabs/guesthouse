/* SPDX-License-Identifier: GPL-2.0 */
#pragma once

/* ------------------------------------------------------------------------
 * Waitqueue Predicates (Non-Sleeping, Safe under TASK_INTERRUPTIBLE)
 * ------------------------------------------------------------------------ */

static bool gh_stream_rx_ready(struct gh_stream_ch *ch, u32 seen_epoch)
{
	bool ready = false;

	if (READ_ONCE(ch->disconnected))
		return true;
	if (READ_ONCE(ch->epoch) != seen_epoch)
		return true;
	if (!down_read_trylock(&ch->io_sem))
		return true;

	if (ch->rx_hdr && ch->tx_hdr) {
		u64 head = smp_load_acquire(&ch->rx_hdr->head);
		u64 tail = READ_ONCE(ch->rx_hdr->tail);

		if (head != tail || !gh_stream_host_connected(ch))
			ready = true;
	} else {
		ready = true;
	}

	up_read(&ch->io_sem);
	return ready;
}

static bool gh_stream_tx_ready(struct gh_stream_ch *ch, u32 seen_epoch)
{
	bool ready = false;

	if (READ_ONCE(ch->disconnected))
		return true;
	if (READ_ONCE(ch->epoch) != seen_epoch)
		return true;
	if (!down_read_trylock(&ch->io_sem))
		return true;

	if (ch->tx_hdr && ch->rx_hdr) {
		u64 head = READ_ONCE(ch->tx_hdr->head);
		u64 tail = smp_load_acquire(&ch->tx_hdr->tail);

		if ((head - tail) < (u64)ch->tx_size ||
		    !gh_stream_host_connected(ch))
			ready = true;
	} else {
		ready = true;
	}

	up_read(&ch->io_sem);
	return ready;
}

/* ------------------------------------------------------------------------
 * Character Device File Operations
 * ------------------------------------------------------------------------ */

static int gh_stream_open(struct inode *inode, struct file *filp)
{
	struct gh_stream_ch *ch =
		container_of(inode->i_cdev, struct gh_stream_ch, cdev);
	int ret;

	if (atomic_cmpxchg(&ch->opened, 0, 1) != 0)
		return -EBUSY;

	kref_get(&ch->sdev->kref);

	down_read(&ch->io_sem);
	if (READ_ONCE(ch->disconnected) || !ch->tx_hdr || !ch->rx_hdr) {
		ret = -ENODEV;
		goto err_unlock;
	}

	ret = gh_stream_check_rings(ch);
	if (ret) {
		if (ret == -EAGAIN)
			ret = -ENODEV;
		goto err_unlock;
	}

	gh_stream_set_guest_connected(ch, 1u);

	WRITE_ONCE(ch->tx_hdr->prod_sleeping, 0u);
	WRITE_ONCE(ch->rx_hdr->cons_sleeping, 0u);
	smp_store_release(&ch->rx_hdr->irq_state, GH_IRQ_ARMED);
	smp_store_release(&ch->tx_hdr->irq_state, GH_IRQ_ARMED);
	smp_mb();

	gh_bus_ring_doorbell(ch->bus, GH_BUS_SVC_STREAM,
			       ch->spec->tx_db_queue, 1u);
	up_read(&ch->io_sem);

	filp->private_data = ch;
	return stream_open(inode, filp);

err_unlock:
	up_read(&ch->io_sem);
	kref_put(&ch->sdev->kref, gh_stream_dev_free);
	atomic_set(&ch->opened, 0);
	return ret;
}

static int gh_stream_release(struct inode *inode, struct file *filp)
{
	struct gh_stream_ch *ch = filp->private_data;

	if (!ch)
		return 0;

	down_read(&ch->io_sem);
	if (!READ_ONCE(ch->disconnected) && ch->tx_hdr && ch->rx_hdr) {
		WRITE_ONCE(ch->tx_hdr->prod_sleeping, 0u);
		WRITE_ONCE(ch->rx_hdr->cons_sleeping, 0u);
		gh_stream_set_guest_connected(ch, 0u);
		smp_mb();

		gh_bus_ring_doorbell(ch->bus, GH_BUS_SVC_STREAM,
				       ch->spec->tx_db_queue, 1u);
	}
	up_read(&ch->io_sem);

	atomic_set(&ch->opened, 0);
	kref_put(&ch->sdev->kref, gh_stream_dev_free);
	return 0;
}

static ssize_t gh_stream_read(struct file *filp, char __user *ubuf,
				size_t count, loff_t *ppos)
{
	struct gh_stream_ch *ch = filp->private_data;
	ssize_t ret;

	if (!count)
		return 0;

	if (filp->f_flags & O_NONBLOCK) {
		if (!mutex_trylock(&ch->rx_lock))
			return -EAGAIN;
	} else {
		if (mutex_lock_interruptible(&ch->rx_lock))
			return -ERESTARTSYS;
	}

	for (;;) {
		struct gh_ring_hdr *rx_hdr;
		u64 head, tail, avail;
		u32 seen_epoch;
		int wret;

		down_read(&ch->io_sem);
		if (READ_ONCE(ch->disconnected) || !ch->rx_hdr || !ch->tx_hdr) {
			up_read(&ch->io_sem);
			ret = -ENODEV;
			break;
		}

		rx_hdr = ch->rx_hdr;
		head = smp_load_acquire(&rx_hdr->head);
		tail = READ_ONCE(rx_hdr->tail);
		avail = head - tail;

		if (unlikely(avail > (u64)ch->rx_size)) {
			dev_warn_ratelimited(ch->dev,
					     "rx ring desync (head=%llu tail=%llu size=%u); resyncing\n",
					     head, tail, ch->rx_size);
			smp_store_release(&rx_hdr->tail, head);
			up_read(&ch->io_sem);
			ret = -EIO;
			break;
		}

		if (avail > 0) {
			size_t to_read = min_t(size_t, count,
					       min_t(u64, avail, GH_STREAM_MAX_CHUNK));
			size_t off = (size_t)(tail & (u64)ch->rx_mask);
			size_t first = min(to_read, (size_t)ch->rx_size - off);
			size_t second = to_read - first;

			if (copy_to_user(ubuf, ch->rx_data + off, first)) {
				up_read(&ch->io_sem);
				ret = -EFAULT;
				break;
			}
			if (second && copy_to_user(ubuf + first, ch->rx_data, second)) {
				up_read(&ch->io_sem);
				ret = -EFAULT;
				break;
			}

			tail += to_read;
			smp_store_release(&rx_hdr->tail, tail);
			smp_mb();

			if (READ_ONCE(rx_hdr->prod_sleeping))
				gh_bus_ring_doorbell(ch->bus, GH_BUS_SVC_STREAM,
						       ch->spec->rx_db_queue, 1u);

			up_read(&ch->io_sem);
			ret = (ssize_t)to_read;
			break;
		}

		/* RX ring empty: check whether host disconnected after draining */
		if (!gh_stream_host_connected(ch)) {
			smp_rmb();
			if (smp_load_acquire(&rx_hdr->head) != tail) {
				up_read(&ch->io_sem);
				continue;
			}
			up_read(&ch->io_sem);
			ret = 0;
			break;
		}

		if (filp->f_flags & O_NONBLOCK) {
			smp_store_release(&rx_hdr->irq_state, GH_IRQ_ARMED);
			smp_mb();
			if (smp_load_acquire(&rx_hdr->head) != tail) {
				up_read(&ch->io_sem);
				continue;
			}
			up_read(&ch->io_sem);
			ret = -EAGAIN;
			break;
		}

		seen_epoch = READ_ONCE(ch->epoch);
		WRITE_ONCE(rx_hdr->cons_sleeping, 1u);
		smp_store_release(&rx_hdr->irq_state, GH_IRQ_ARMED);
		smp_mb();

		if (smp_load_acquire(&rx_hdr->head) != tail ||
		    !gh_stream_host_connected(ch)) {
			WRITE_ONCE(rx_hdr->cons_sleeping, 0u);
			up_read(&ch->io_sem);
			continue;
		}

		up_read(&ch->io_sem);

		wret = wait_event_interruptible(ch->rx_wq,
						gh_stream_rx_ready(ch, seen_epoch));

		down_read(&ch->io_sem);
		if (!READ_ONCE(ch->disconnected) && ch->rx_hdr)
			WRITE_ONCE(ch->rx_hdr->cons_sleeping, 0u);
		up_read(&ch->io_sem);

		if (wret) {
			ret = wret;
			break;
		}
	}

	mutex_unlock(&ch->rx_lock);
	return ret;
}

static ssize_t gh_stream_write(struct file *filp, const char __user *ubuf,
				 size_t count, loff_t *ppos)
{
	struct gh_stream_ch *ch = filp->private_data;
	size_t written = 0;
	ssize_t ret = 0;

	if (!count)
		return 0;

	if (filp->f_flags & O_NONBLOCK) {
		if (!mutex_trylock(&ch->tx_lock))
			return -EAGAIN;
	} else {
		if (mutex_lock_interruptible(&ch->tx_lock))
			return -ERESTARTSYS;
	}

	while (written < count) {
		struct gh_ring_hdr *tx_hdr;
		u64 head, tail, used, free_bytes;
		u32 seen_epoch;
		int wret;

		down_read(&ch->io_sem);
		if (READ_ONCE(ch->disconnected) || !ch->tx_hdr || !ch->rx_hdr) {
			up_read(&ch->io_sem);
			ret = written ? (ssize_t)written : -ENODEV;
			break;
		}

		if (!gh_stream_host_connected(ch)) {
			up_read(&ch->io_sem);
			ret = written ? (ssize_t)written : -EPIPE;
			break;
		}

		tx_hdr = ch->tx_hdr;
		head = READ_ONCE(tx_hdr->head);
		tail = smp_load_acquire(&tx_hdr->tail);
		used = head - tail;

		if (unlikely(used > (u64)ch->tx_size)) {
			dev_warn_ratelimited(ch->dev,
					     "tx ring desync (head=%llu tail=%llu size=%u)\n",
					     head, tail, ch->tx_size);
			up_read(&ch->io_sem);
			ret = written ? (ssize_t)written : -EIO;
			break;
		}

		free_bytes = (u64)ch->tx_size - used;
		if (free_bytes > 0) {
			size_t chunk = min_t(size_t, count - written,
					     min_t(u64, free_bytes, GH_STREAM_MAX_CHUNK));
			size_t off = (size_t)(head & (u64)ch->tx_mask);
			size_t first = min(chunk, (size_t)ch->tx_size - off);
			size_t second = chunk - first;

			if (copy_from_user(ch->tx_data + off, ubuf + written, first)) {
				up_read(&ch->io_sem);
				ret = written ? (ssize_t)written : -EFAULT;
				break;
			}
			if (second &&
			    copy_from_user(ch->tx_data, ubuf + written + first, second)) {
				up_read(&ch->io_sem);
				ret = written ? (ssize_t)written : -EFAULT;
				break;
			}

			if (READ_ONCE(tx_hdr->prod_sleeping))
				WRITE_ONCE(tx_hdr->prod_sleeping, 0u);

			head += chunk;
			smp_store_release(&tx_hdr->head, head);
			smp_mb();

			if (READ_ONCE(tx_hdr->cons_sleeping)) {
				gh_bus_ring_doorbell(ch->bus, GH_BUS_SVC_STREAM,
						       ch->spec->tx_db_queue, 1u);
				WRITE_ONCE(tx_hdr->prod_kicks,
					   READ_ONCE(tx_hdr->prod_kicks) + 1);
			}

			written += chunk;
			up_read(&ch->io_sem);

			if (written < count && signal_pending(current)) {
				ret = (ssize_t)written;
				break;
			}
			continue;
		}

		/* TX ring full */
		if (filp->f_flags & O_NONBLOCK) {
			WRITE_ONCE(tx_hdr->prod_sleeping, 1u);
			smp_store_release(&tx_hdr->irq_state, GH_IRQ_ARMED);
			smp_mb();
			if ((head - smp_load_acquire(&tx_hdr->tail)) < (u64)ch->tx_size) {
				WRITE_ONCE(tx_hdr->prod_sleeping, 0u);
				up_read(&ch->io_sem);
				continue;
			}
			up_read(&ch->io_sem);
			ret = written ? (ssize_t)written : -EAGAIN;
			break;
		}

		seen_epoch = READ_ONCE(ch->epoch);
		WRITE_ONCE(tx_hdr->prod_full, READ_ONCE(tx_hdr->prod_full) + 1);
		WRITE_ONCE(tx_hdr->prod_sleeping, 1u);
		smp_store_release(&tx_hdr->irq_state, GH_IRQ_ARMED);
		smp_mb();

		if ((head - smp_load_acquire(&tx_hdr->tail)) < (u64)ch->tx_size ||
		    !gh_stream_host_connected(ch)) {
			WRITE_ONCE(tx_hdr->prod_sleeping, 0u);
			up_read(&ch->io_sem);
			continue;
		}

		if (READ_ONCE(tx_hdr->cons_sleeping))
			gh_bus_ring_doorbell(ch->bus, GH_BUS_SVC_STREAM,
					       ch->spec->tx_db_queue, 1u);

		up_read(&ch->io_sem);

		wret = wait_event_interruptible(ch->tx_wq,
						gh_stream_tx_ready(ch, seen_epoch));

		down_read(&ch->io_sem);
		if (!READ_ONCE(ch->disconnected) && ch->tx_hdr)
			WRITE_ONCE(ch->tx_hdr->prod_sleeping, 0u);
		up_read(&ch->io_sem);

		if (wret) {
			ret = written ? (ssize_t)written : wret;
			break;
		}
	}

	if (written == count)
		ret = (ssize_t)written;

	mutex_unlock(&ch->tx_lock);
	return ret;
}

static __poll_t gh_stream_poll(struct file *filp,
				 struct poll_table_struct *wait)
{
	struct gh_stream_ch *ch = filp->private_data;
	__poll_t mask = 0;
	u64 rx_head, rx_tail, tx_head, tx_tail;
	bool host_up;

	poll_wait(filp, &ch->rx_wq, wait);
	poll_wait(filp, &ch->tx_wq, wait);

	down_read(&ch->io_sem);
	if (READ_ONCE(ch->disconnected) || !ch->rx_hdr || !ch->tx_hdr) {
		up_read(&ch->io_sem);
		return EPOLLHUP | EPOLLERR;
	}

	host_up = gh_stream_host_connected(ch);

	/* RX readiness & EOF/HUP */
	rx_head = smp_load_acquire(&ch->rx_hdr->head);
	rx_tail = READ_ONCE(ch->rx_hdr->tail);
	if (rx_head != rx_tail) {
		mask |= EPOLLIN | EPOLLRDNORM;
	} else if (!host_up) {
		smp_rmb();
		if (smp_load_acquire(&ch->rx_hdr->head) != rx_tail)
			mask |= EPOLLIN | EPOLLRDNORM;
		else
			mask |= EPOLLHUP;
	} else {
		smp_store_release(&ch->rx_hdr->irq_state, GH_IRQ_ARMED);
		smp_mb();
		if (smp_load_acquire(&ch->rx_hdr->head) != rx_tail)
			mask |= EPOLLIN | EPOLLRDNORM;
		else if (!gh_stream_host_connected(ch))
			mask |= EPOLLHUP;
	}

	/* TX readiness */
	tx_head = READ_ONCE(ch->tx_hdr->head);
	tx_tail = smp_load_acquire(&ch->tx_hdr->tail);
	if (host_up) {
		if ((tx_head - tx_tail) < (u64)ch->tx_size) {
			if (READ_ONCE(ch->tx_hdr->prod_sleeping))
				WRITE_ONCE(ch->tx_hdr->prod_sleeping, 0u);
			mask |= EPOLLOUT | EPOLLWRNORM;
		} else {
			WRITE_ONCE(ch->tx_hdr->prod_sleeping, 1u);
			smp_store_release(&ch->tx_hdr->irq_state, GH_IRQ_ARMED);
			smp_mb();
			if ((tx_head - smp_load_acquire(&ch->tx_hdr->tail)) < (u64)ch->tx_size) {
				WRITE_ONCE(ch->tx_hdr->prod_sleeping, 0u);
				mask |= EPOLLOUT | EPOLLWRNORM;
			}
		}
	}

	up_read(&ch->io_sem);
	return mask;
}

static const struct file_operations gh_stream_fops = {
	.owner   = THIS_MODULE,
	.open    = gh_stream_open,
	.release = gh_stream_release,
	.read    = gh_stream_read,
	.write   = gh_stream_write,
	.poll    = gh_stream_poll,
};
