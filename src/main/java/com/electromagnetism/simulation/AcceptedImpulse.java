package com.electromagnetism.simulation;

import java.util.Objects;
import java.util.UUID;

/** Create can spend accepted traction impulse (N·s) in the issuing tick or the next tick. */
public final class AcceptedImpulse {
    private UUID session;
    private double through=-1, impulse;
    private long issuedTick=Long.MIN_VALUE;
    private double driveDirection;

    public void accept(UUID session,double start,double end,double meanForce,long tick) {
        Objects.requireNonNull(session);
        if(!Double.isFinite(start)||!Double.isFinite(end)||!Double.isFinite(meanForce)
                ||start<0||end<start||end-start>0.05+1e-9)
            throw new IllegalArgumentException("Invalid accepted traction interval");
        if(!session.equals(this.session)){clear();this.session=session;through=-1;}
        // Replaying an accepted interval must not replenish impulse already spent by Create.
        if(end<=through)return;
        if(start<through)throw new IllegalArgumentException("Overlapping traction receipt");
        expire(tick);
        // Publishing new impulse must not extend the lifetime of an older balance.
        if(issuedTick!=tick)clear();
        double next=impulse+meanForce*(end-start);
        if(!Double.isFinite(next))throw new IllegalArgumentException("Nonfinite accepted impulse");
        impulse=next;through=end;issuedTick=tick;
        if (end > start && meanForce != 0) driveDirection = Math.signum(meanForce);
    }

    public void expire(long tick) {
        if(issuedTick!=Long.MIN_VALUE && (tick<issuedTick || tick-issuedTick>1))clear();
    }

    public double available(double direction) {return Math.max(0,Math.signum(direction)*impulse);}

    // Keep the cap active after the last newton-second is spent in this tick.
    public boolean drives(double direction) {return driveDirection != 0 && driveDirection == Math.signum(direction);}

    /** Return the signed impulse spent in N·s. Opposite-direction requests spend zero. */
    public double consume(double requested) {
        if(!Double.isFinite(requested))throw new IllegalArgumentException("Nonfinite impulse request");
        double spent=Math.copySign(Math.min(Math.abs(requested),available(requested)),requested);
        impulse-=spent;return spent;
    }

    public void clear(){impulse=0;driveDirection=0;issuedTick=Long.MIN_VALUE;}
}
