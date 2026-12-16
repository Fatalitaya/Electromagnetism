package com.electromagnetism.integration.cee.world;

import com.electromagnetism.simulation.FaultDomainManager;
import net.minecraft.nbt.*;
import java.util.*;
import static com.electromagnetism.simulation.SimulationProtocol.*;

final class NativeWorldPersistence {
    private NativeWorldPersistence() {}
    static void requireFields(CompoundTag tag, int type, String... keys) {
        for (String key : keys) {
            if (!tag.contains(key, type))
                throw new IllegalArgumentException("Missing or invalid electrical field: " + key);
        }
    }

    static ListTag records(CompoundTag tag, String key) {
        if (!(tag.get(key) instanceof ListTag list) || (!list.isEmpty() && list.getElementType() != Tag.TAG_COMPOUND))
            throw new IllegalArgumentException("Missing or invalid electrical records: " + key);
        return list;
    }

    static Revision revision(CompoundTag tag) {
        requireFields(tag, Tag.TAG_LONG, "Topology", "Parameters", "Sequence");
        if (!tag.hasUUID("Session"))
            throw new IllegalArgumentException("Incomplete electrical revision");
        return new Revision(tag.getUUID("Session"), tag.getLong("Topology"), tag.getLong("Parameters"), tag.getLong("Sequence"));
    }

    static void restoreDomains(CompoundTag retained,FaultDomainManager coordinator,
                               ListTag quarantinedDomains,Set<UUID> quarantinedSessions) {
        var records=records(retained, "Domains");
        if(records.isEmpty())throw new IllegalArgumentException("Invalid saved fault domains");
        var sessionCounts=new HashMap<UUID,Integer>();
        var memberCounts=new HashMap<DeviceId,Integer>();
        for(var value:records) {
            var record=(CompoundTag)value;
            if(record.hasUUID("Session"))sessionCounts.merge(record.getUUID("Session"),1,Integer::sum);
            try {
                var members=NativeWorldPersistence.members(record);
                members.forEach(id->memberCounts.merge(id,1,Integer::sum));
            } catch (RuntimeException invalid) {
                // Quarantine the original record during the restore pass below.
            }
        }
        for(var value:records) {
            var record=(CompoundTag)value;
            Set<DeviceId> members=null;
            try {
                members=NativeWorldPersistence.members(record);
                if(record.hasUUID("Session") && sessionCounts.get(record.getUUID("Session"))==1
                        && members.stream().noneMatch(id->memberCounts.get(id)>1)) {
                    coordinator.restore(NativeWorldPersistence.decodeDomain(record,members));
                    continue;
                }
                coordinator.quarantine(members,"Ambiguous saved electrical domain ownership");
            } catch(RuntimeException invalid) {
                coordinator.quarantine(members,"Electrical domain restore failed: "+invalid.getMessage());
            }
            quarantinedDomains.add(record.copy());
            if(record.hasUUID("Session"))quarantinedSessions.add(record.getUUID("Session"));
        }
    }

    private static Set<DeviceId> members(CompoundTag domain) {
        var members=new HashSet<DeviceId>();
        for(var member:records(domain, "Members")) {
            var id=(CompoundTag)member;
            if (!id.hasUUID("Instance") || !id.contains("Generation", Tag.TAG_LONG))
                throw new IllegalArgumentException("Incomplete saved device identity");
            if(!members.add(new DeviceId(id.getUUID("Instance"),id.getLong("Generation"))))
                throw new IllegalArgumentException("Duplicate saved fault-domain member");
        }
        return members;
    }

    static FaultDomainManager.SavedDomain decodeDomain(CompoundTag domain,Set<DeviceId> members) {
        var revision = revision(domain);
        requireFields(domain, Tag.TAG_DOUBLE, "AcceptedTime");
        requireFields(domain, Tag.TAG_BYTE_ARRAY, "State", "TickBoundary");
        var snapshot = new Snapshot(revision, domain.getDouble("AcceptedTime"), domain.getByteArray("State"));
        // JNI restore validates the revision and accepted time against the native payload.
        return new FaultDomainManager.SavedDomain(snapshot, domain.getByteArray("TickBoundary"), members);
    }

    static CompoundTag encodeDomains(FaultDomainManager.Saved saved) {
        var tag=new CompoundTag();var domains=new ListTag();
        for(var savedDomain:saved.domains()) {
            var snapshot=savedDomain.snapshot();var revision=snapshot.revision();var domain=new CompoundTag();
            domain.putUUID("Session",revision.session());domain.putLong("Topology",revision.topology());domain.putLong("Parameters",revision.parameters());domain.putLong("Sequence",revision.sequence());
            var members = new ListTag();
            for (var member : savedDomain.members()) {
                var id = new CompoundTag();
                id.putUUID("Instance", member.instance());
                id.putLong("Generation", member.generation());
                members.add(id);
            }
            domain.put("Members", members);
            domain.putDouble("AcceptedTime",snapshot.acceptedTime());
            domain.putByteArray("State",snapshot.payload());domain.putByteArray("TickBoundary",savedDomain.boundary());domains.add(domain);
        }
        tag.put("Domains",domains);
        return tag;
    }
    static CompoundTag encode(FaultDomainManager.Saved saved,CompoundTag environment,ListTag assemblies,ListTag events) {
        var tag=encodeDomains(saved);
        tag.put("Environment",environment.copy());
        tag.put("AssemblyIdentities",assemblies.copy());
        tag.put("ConfirmedEvents",events.copy());
        return tag;
    }
}
