Time server monitors
====================

An ``ntp`` monitor asks a time server for the time, like the Pi's own
time service does. It answers two questions at once: does the time
server work, and is the clock of the Pi right? Available since kinomi 1.5.

.. literalinclude:: /examples/catalog/monitors/time-server.toml
   :language: toml
   :caption: monitors/time-server.toml

A Raspberry Pi has no battery-backed clock. After a power cut it starts
with an old time, and if its time service cannot reach a time server
(no internet, a firewall, a broken DNS), the clock stays wrong: log
entries, certificate checks and everything with a date go wrong with it.
This monitor notices.

The message says how good the server is (its *stratum*: 1 has its own
reference clock, 2 asks a stratum-1 server, and so on) and how far the
Pi's clock is off:

.. code-block:: text

   stratum 2, offset +3 ms

``+`` means the Pi is behind, ``-`` that it is ahead. The latency on the
pages is the round trip to the server.

Your own time server
--------------------

To check the time server in your network (e.g. the router, or a Pi with
a GPS receiver), give its address as ``host``. A server that answers but
has lost its own time source says so (``server not synchronized``).

kinomi only reads the time; it never sets the Pi's clock. That is the
job of the system's time service (``systemd-timesyncd`` on Raspberry Pi
OS).

Keys
----

.. list-table::
   :header-rows: 1
   :widths: 25 20 55

   * - Key
     - Default
     - Meaning
   * - ``host``
     - (required)
     - The time server, e.g. ``pool.ntp.org`` or ``192.168.1.1``.
   * - ``offset_warn``
     - ``"1s"``
     - ⚠ WARN when the Pi's clock is further off; ``"0s"`` off.
   * - ``offset_fail``
     - ``"0s"`` (off)
     - Failure when it is further off.

Messages you may see
--------------------

.. list-table::
   :widths: 45 55

   * - ``stratum 2, offset +3 ms``
     - All good.
   * - ``stratum 2, offset -1.2 s, clock off``
     - The Pi's clock is further off than ``offset_warn`` or
       ``offset_fail``. Is its time service running?
       (``timedatectl`` shows it.)
   * - ``server not synchronized``
     - The server answers, but has no good time itself.
   * - ``server refused (kiss-o'-death)``
     - The server does not want to answer (too many requests, or not
       allowed). Check less often, or use another server.
   * - ``timeout``
     - No answer: the server is down, or UDP port 123 is blocked on the
       way.
   * - ``connection refused``
     - The host is there, but no time server answers on port 123.
   * - ``host not found``, ``host unreachable``, ``network unreachable``
     - The name does not resolve, or the Pi has no route to it.
   * - ``invalid reply``
     - The answer makes no sense (e.g. a round trip longer than the
       time waited).
