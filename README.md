# Electromagnetism

**Electrical lighting, electronics, and instruments for Create: Electro Energetics.**

### Circuit protection

With damage enabled, a rated rectifier fails when its junction reaches 393.15 K
or its instantaneous absorbed power reaches 100 times its continuous rating.
Insulation begins conducting above its withstand voltage and fails at twice
that voltage or at its thermal limit. The component models use fixed surge
limits. A timeout or rejected solve cannot trigger damage.

The server removes the affected device at the confirmed event boundary. The
solver accounts for its stored energy and continues the remaining circuit.
Replace destroyed devices and reconnect their wires before reusing a fixture.

The AutoJS `half-wave-short` benchmark uses the mixed diode bridge at 32 rpm
throughout. At 256 rpm the ordinary diodes can break down before the fault
wire closes. The benchmark checks a powered baseline, then records 100 ticks
including the fault, component removal and at least 20 ticks after isolation.
