UDP monitors
============

A ``udp`` monitor sends one request to a UDP port and waits for the
answer. Many devices and services speak UDP instead of TCP: printers,
switches and NAS boxes (SNMP), STUN/TURN servers for video calls, game
servers. Available since kinomi 1.6.

.. literalinclude:: /examples/catalog/monitors/printer-snmp.toml
   :language: toml
   :caption: monitors/printer-snmp.toml

Unlike TCP, UDP has no connection: a service only shows it is there by
answering. So kinomi needs a request the service answers, in ``send``
(text) or ``send_hex`` (bytes, as hex digits). The examples on this page
are ready to use; for other protocols, the documentation of the service or
a capture with Wireshark shows what a client sends.

Without ``expect``, any answer counts. With ``expect`` (text) or
``expect_hex``, the answer must contain these bytes. kinomi only searches
the answer; it never shows or stores it.

UDP can lose packets. If no answer comes, kinomi sends the request again
after 1 second and after 2 more seconds, as long as ``timeout`` allows.

A STUN or TURN server
---------------------

For your own coturn (e.g. for Nextcloud Talk) or any other STUN server:

.. literalinclude:: /examples/catalog/monitors/turn-server.toml
   :language: toml
   :caption: monitors/turn-server.toml

Text protocols
--------------

``send`` takes TOML escapes for line ends and other control characters:

.. code-block:: toml

   [udp]
   host = "192.168.1.40"
   port = 7
   send = "kinomi\r\n"
   expect = "kinomi"

What does not work
------------------

Some services never answer a stranger: **WireGuard** stays silent unless
the request comes from a known peer with the right key, and **syslog**
never answers at all. For them, no answer is ``timeout``, not "up". Check
something else instead: a ``ping`` to the other end of the tunnel, or a
``command`` monitor on the receiving side.

DNS and NTP are UDP too, but have their own monitors that understand the
answer: :doc:`dns` and :doc:`ntp`.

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
     - The device or server, e.g. ``192.168.1.30`` or ``turn.example.org``.
   * - ``port``
     - (required)
     - The UDP port, 1-65535.
   * - ``send`` / ``send_hex``
     - (one is required)
     - The request, 1-1024 bytes. ``send_hex``: pairs of hex digits, spaces
       and line breaks between pairs are allowed (``"00 01 ff"``,
       ``"0001ff"``).
   * - ``expect`` / ``expect_hex``
     - none
     - Bytes the answer must contain (1-256). Without: any answer is fine.

Messages you may see
--------------------

.. list-table::
   :widths: 40 60

   * - ``reply received``, ``reply ok``
     - An answer came (``reply ok``: with the ``expect`` bytes).
   * - ``unexpected reply``
     - An answer came, but without the ``expect`` bytes: another service
       on that port, or an error answer (e.g. SNMP "no such object").
   * - ``connection refused``
     - The host is there, but nothing listens on that port.
   * - ``timeout``
     - No answer: the service is down, ignores the request (SNMP ignores
       a wrong community), or a firewall drops the packets.
   * - ``host not found``, ``host unreachable``, ``network unreachable``
     - The name does not resolve, or the Pi has no route to it.
