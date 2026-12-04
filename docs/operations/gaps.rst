When kinomi was not running
===========================

While the Pi is off, has lost power, or kinomi crashed or was stopped,
nothing is checked and nobody is told. kinomi notices such a **gap** when
it runs again and reports it, so you know that your monitoring had a hole
(and since when). Available since kinomi 1.4.

.. code-block:: toml
   :caption: kinomi.toml

   [time]
   ntp_server = "pool.ntp.org"    # optional, recommended on a Pi

   [gaps]
   alert_after = "15m"            # report gaps of at least 15 minutes
   notifications = ["phone"]      # default: the notifiers of [defaults]

After a power cut of two and a half hours you then get:

.. code-block:: text

   GAP: kinomi on raspberrypi was not running for 2 h 28 min (power loss or crash) until 2026-12-04 05:40 CET

The reason is ``stopped`` when kinomi was stopped properly (also by a
shutdown of the Pi), ``power loss or crash`` otherwise, and ``system
paused`` when the whole system was frozen while kinomi ran. Short
restarts, e.g. for an update, stay below ``alert_after`` (at least 2
minutes).

The clock of a Raspberry Pi
---------------------------

A Raspberry Pi has no battery-backed clock. After a power cut it starts
with the time it saved before (often an hour or more behind), until it
has asked a time server on the internet. Measured with that time, a long
gap would look short. So kinomi waits until it can trust the clock, and
only then measures:

* with ``ntp_server``: as soon as that server answers. kinomi asks it
  once after the start (again every 30 seconds while the network is not
  up yet) how far the Pi's clock is off, and corrects by that. It also
  writes the offset to the log, and warns if the clock is more than 10
  seconds off. kinomi never changes the clock itself: that needs root.
* without it: as soon as the system's own time service has synchronized
  the clock (``systemd-timesyncd``, the default on Raspberry Pi OS), or
  when the Pi has been running for 15 minutes.

So the gap notification may come a few seconds to minutes after the
start. ``pool.ntp.org`` is a good choice for ``ntp_server``; a time
server in your network (e.g. your router) works too, as long as it is
synchronized itself.

Notifications
-------------

The ``gap`` message goes to the notifiers in ``[gaps] notifications``.
A notifier that lists its ``events`` (see :doc:`/notifications/index`)
needs ``"gap"`` in that list. ``check-config`` warns if no notifier
would get it.

A gap is reported after the fact. To hear about it while the Pi is still
off, a second machine has to watch it: see :doc:`two-pis`.
