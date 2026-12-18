The Pi itself (system)
======================

A ``system`` monitor watches the machine kinomi runs on: free disk space,
available memory, temperature or load. kinomi reads the values from the
kernel; nothing needs to be installed. Available since kinomi 1.6.

.. literalinclude:: /examples/catalog/monitors/sd-card.toml
   :language: toml
   :caption: monitors/sd-card.toml

Each monitor checks one value (``check``), so each has its own line on the
pages and its own notifications. ``warn`` and ``fail`` say when a value is
bad; leave them out for the defaults below.

.. list-table::
   :header-rows: 1
   :widths: 15 35 25 25

   * - ``check``
     - Bad when ...
     - ``warn`` / ``fail`` default
     - Message
   * - ``disk``
     - less space is free than ``"10%"``, ``"500MB"``, ``"2GB"`` (on the
       file system of ``path``, default ``/``)
     - ``"20%"`` / ``"10%"``
     - ``/: 23% free (4.1 GB of 15.9 GB)``
   * - ``memory``
     - less memory is available than ``"10%"`` or ``"200MB"``
     - ``"10%"`` / ``"5%"``
     - ``38% available (380 MB of 1.0 GB)``
   * - ``temperature``
     - it is hotter than this many °C
     - ``70`` / ``80``
     - ``52.6 °C``
   * - ``load``
     - the load average (5 minutes) per CPU is higher than this
     - ``2.0`` / off
     - ``load 0.42 (4 CPUs)``

``"0%"`` (``disk``, ``memory``) or ``0`` (``temperature``, ``load``) turns
a limit off. Sizes are decimal (1 GB = 1000 MB).

Temperature
-----------

.. literalinclude:: /examples/catalog/monitors/pi-temperature.toml
   :language: toml
   :caption: monitors/pi-temperature.toml

A Raspberry Pi slows itself down from about 80 °C, more and more up to
the hard limit of 85 °C (a Pi 3B+ already a little from 60 °C). The
sensor is ``/sys/class/thermal/thermal_zone0``; on boards with several
zones choose another with ``zone = 1`` (``cat
/sys/class/thermal/thermal_zone*/type`` lists them). ``check-config``
warns if the sensor does not exist.

Other disks
-----------

``path`` may be any directory on the file system to check, e.g. a USB disk
mounted at ``/mnt/backup``. A network share (NFS, SMB) that hangs makes the
check fail with ``timeout`` instead of blocking kinomi.

The space counted as free is the space kinomi's user can use: like ``df``,
without the part reserved for root.

Monitors of other machines
--------------------------

These checks only see the machine kinomi runs on. For other machines, let
them report with a :doc:`push` monitor (a script with ``df``), or use a
:doc:`command` monitor with ``check_by_ssh`` or SNMP (:doc:`udp`).

Keys
----

.. list-table::
   :header-rows: 1
   :widths: 25 20 55

   * - Key
     - Default
     - Meaning
   * - ``check``
     - (required)
     - ``disk``, ``memory``, ``temperature`` or ``load``.
   * - ``path``
     - ``"/"``
     - ``disk`` only: an absolute path on the file system.
   * - ``zone``
     - ``0``
     - ``temperature`` only: the thermal zone.
   * - ``warn``, ``fail``
     - see above
     - Sizes as text (``"10%"``, ``"2GB"``), temperatures and loads as
       numbers.

Messages you may see
--------------------

Besides the values above: ``path not found``, ``permission denied``,
``no temperature sensor``, ``cannot read`` and ``timeout``.
