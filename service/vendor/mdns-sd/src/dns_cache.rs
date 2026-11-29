//! A cache for DNS records.
//!
//! This is an internal implementation, not visible to the public API.

#[cfg(feature = "logging")]
use crate::log::{debug, trace};
use crate::{
    dns_parser::{DnsAddress, DnsPointer, DnsRecordBox, DnsSrv, RRType},
    service_info::{split_sub_domain, valid_ip_on_intf, valid_two_addrs_on_intf},
};
use if_addrs::Interface;
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::OnceLock,
    time::Instant,
};

// What the cache keeps at most. A record over a limit is not taken in:
// what the cache holds stays (the instances found first stay found), and
// a record refused now comes in when there is room again. Dropping held
// records instead would take the short-lived ones (the port and the
// addresses) of every instance on a large network, again and again.
/// Instances of one browsed service type.
pub(crate) const MAX_INSTANCES_PER_TYPE: usize = 512;
/// Names in the whole cache, of all record types.
const MAX_NAMES: usize = 8192;
/// Records of one type under one name (several addresses of a host).
const MAX_RECORDS_PER_NAME: usize = 16;

/// A cache for all types of DNS records.
pub(crate) struct DnsCache {
    /// DnsPointer records indexed by ty_domain
    ptr: HashMap<String, Vec<DnsRecordBox>>,

    /// DnsSrv records indexed by the fullname of an instance
    srv: HashMap<String, Vec<DnsRecordBox>>,

    /// DnsTxt records indexed by the fullname of an instance
    txt: HashMap<String, Vec<DnsRecordBox>>,

    /// DnsAddr records indexed by the hostname in lowercase.
    addr: HashMap<String, Vec<DnsRecordBox>>,

    /// A reverse lookup table from "instance fullname" to "subtype PTR name"
    subtype: HashMap<String, String>,

    /// Negative responses:
    /// A map from "instance fullname" to DnsNSec.
    nsec: HashMap<String, Vec<DnsRecordBox>>,
}

impl DnsCache {
    pub(crate) fn new() -> Self {
        Self {
            ptr: HashMap::new(),
            srv: HashMap::new(),
            txt: HashMap::new(),
            addr: HashMap::new(),
            subtype: HashMap::new(),
            nsec: HashMap::new(),
        }
    }

    pub(crate) fn all_ptr(&self) -> &HashMap<String, Vec<DnsRecordBox>> {
        &self.ptr
    }

    /// Only current records contribute a wake-up. A refreshed record replaces
    /// its old deadlines, including when its new lifetime is shorter.
    pub(crate) fn next_deadline(&self, refreshed_at: u64) -> Option<u64> {
        IntoIterator::into_iter([&self.ptr, &self.srv, &self.txt, &self.addr, &self.nsec])
            .flat_map(|table| table.values().flatten())
            .map(|r| {
                let refresh = r.get_record().get_refresh_time();
                if refresh > refreshed_at { refresh.min(r.get_expire()) } else { r.get_expire() }
            }).min()
    }

    pub(crate) fn has_txt(&self, instance: &str, now: u64) -> bool {
        self.get_txt(instance).is_some_and(|records| records.iter().any(|r| !r.expires_soon(now)))
    }

    pub(crate) fn missing_questions<'a>(&'a self, instance: &'a str, now: u64) -> Vec<(&'a str, RRType)> {
        let mut questions = Vec::new();
        if !self.has_txt(instance, now) {
            questions.push((instance, RRType::TXT));
        }
        let srv = self.get_srv(instance).into_iter().flatten().find(|r| !r.expires_soon(now))
            .and_then(|r| r.any().downcast_ref::<DnsSrv>());
        match srv {
            None => questions.push((instance, RRType::SRV)),
            Some(srv) if !self.get_addr(srv.host()).is_some_and(|records| records.iter().any(|r| !r.expires_soon(now))) => {
                questions.extend([(srv.host(), RRType::A), (srv.host(), RRType::AAAA)]);
            }
            _ => {}
        }
        questions
    }

    /// Whether a record the cache doesn't hold yet may come in (a record
    /// it holds is renewed and withdrawn whatever this says).
    pub(crate) fn has_room_for(&self, record: &DnsRecordBox) -> bool {
        let name = record.get_name();
        let (held, most) = match record.get_type() {
            RRType::PTR => (self.ptr.get(name), MAX_INSTANCES_PER_TYPE),
            RRType::SRV => (self.srv.get(name), MAX_RECORDS_PER_NAME),
            RRType::TXT => (self.txt.get(name), MAX_RECORDS_PER_NAME),
            RRType::A | RRType::AAAA => (self.addr.get(&name.to_lowercase()), MAX_RECORDS_PER_NAME),
            RRType::NSEC => (self.nsec.get(&name.to_lowercase()), MAX_RECORDS_PER_NAME),
            _ => return false,
        };
        match held {
            Some(records) => records.len() < most,
            None => self.ptr.len() + self.srv.len() + self.txt.len() + self.addr.len() + self.nsec.len() < MAX_NAMES,
        }
    }

    /// Count all PTR records in the cache.
    pub(crate) fn ptr_count(&self) -> usize {
        self.ptr.values().map(|v| v.len()).sum()
    }

    pub(crate) fn srv_count(&self) -> usize {
        self.srv.values().map(|v| v.len()).sum()
    }

    pub(crate) fn txt_count(&self) -> usize {
        self.txt.values().map(|v| v.len()).sum()
    }

    pub(crate) fn addr_count(&self) -> usize {
        self.addr.values().map(|v| v.len()).sum()
    }

    pub(crate) fn nsec_count(&self) -> usize {
        self.nsec.values().map(|v| v.len()).sum()
    }

    pub(crate) fn subtype_count(&self) -> usize {
        self.subtype.len()
    }

    pub(crate) fn get_ptr(&self, ty_domain: &str) -> Option<&Vec<DnsRecordBox>> {
        self.ptr.get(ty_domain)
    }

    pub(crate) fn get_srv(&self, fullname: &str) -> Option<&Vec<DnsRecordBox>> {
        self.srv.get(fullname)
    }

    pub(crate) fn get_txt(&self, fullname: &str) -> Option<&Vec<DnsRecordBox>> {
        self.txt.get(fullname)
    }

    pub(crate) fn get_addr(&self, hostname: &str) -> Option<&Vec<DnsRecordBox>> {
        self.addr.get(&hostname.to_lowercase())
    }

    /// A reverse lookup table from "instance fullname" to "subtype PTR name"
    pub(crate) fn get_subtype(&self, fullname: &str) -> Option<&String> {
        self.subtype.get(fullname)
    }

    /// Returns the list of instances that has `host` as its hostname.
    pub(crate) fn get_instances_on_host(&self, host: &str) -> Vec<String> {
        self.srv
            .iter()
            .filter_map(|(instance, srv_list)| {
                if let Some(item) = srv_list.first() {
                    if let Some(dns_srv) = item.any().downcast_ref::<DnsSrv>() {
                        if dns_srv.host() == host {
                            return Some(instance.clone());
                        }
                    }
                }
                None
            })
            .collect()
    }

    /// Returns a hashmap of hostnames and their addresses for a given `host`.
    ///
    /// Note that the keys in the returned HashMap are the same hostname, with different cases
    /// of letters (e.g. "example.local.", "Example.local.", "EXAMPLE.local.").
    pub(crate) fn get_addresses_for_host(&self, host: &str) -> HashMap<String, HashSet<IpAddr>> {
        let hostname_lower = host.to_lowercase();
        let mut result = HashMap::new();

        if let Some(records) = self.addr.get(&hostname_lower) {
            for record in records {
                if let Some(dns_addr) = record.any().downcast_ref::<DnsAddress>() {
                    let record_name = record.get_name().to_string();
                    let address = dns_addr.address();

                    // Use the entry API to insert or update the HashSet for the record_name
                    result
                        .entry(record_name)
                        .or_insert_with(HashSet::new)
                        .insert(address);
                }
            }
        }

        result
    }

    /// Returns a list of resource records (name, rr_type) that need to be queried in order to
    /// verify the `instance`.
    ///
    /// If `expire_at` is not None, the resource records' expire time will be updated.
    pub(crate) fn service_verify_queries(
        &mut self,
        instance: &str,
        expire_at: Option<u64>,
    ) -> Vec<(String, RRType)> {
        let Some(srv_vec) = self.srv.get_mut(instance) else {
            return Vec::new();
        };

        let mut query_vec = vec![(instance.to_string(), RRType::SRV)];

        for srv in srv_vec {
            if let Some(new_expire) = expire_at {
                srv.set_expire_sooner(new_expire);
            }

            let Some(srv_record) = srv.any().downcast_ref::<DnsSrv>() else {
                continue;
            };

            // Will verify addresses for the hostname.
            query_vec.push((srv_record.host().to_string(), RRType::A));
            query_vec.push((srv_record.host().to_string(), RRType::AAAA));

            if let Some(new_expire) = expire_at {
                if let Some(addrs) = self.addr.get_mut(srv_record.host()) {
                    for addr in addrs {
                        addr.set_expire_sooner(new_expire);
                    }
                }
            }
        }

        query_vec
    }

    /// Update a DNSRecord TTL if already exists, otherwise insert a new record.
    ///
    /// Returns `None` if `incoming` is invalid / unrecognized, otherwise returns
    /// (a new record, true) or (existing record with TTL updated, false).
    ///
    pub(crate) fn add_or_update(
        &mut self,
        intf: &Interface,
        incoming: DnsRecordBox,
        is_for_us: bool,
    ) -> Option<(&DnsRecordBox, bool)> {
        let entry_name = incoming.get_name().to_string();

        // If it is PTR with subtype, store a mapping from the instance fullname
        // to the subtype in this cache.
        if incoming.get_type() == RRType::PTR && is_for_us {
            let (_, subtype_opt) = split_sub_domain(&entry_name);
            if let Some(subtype) = subtype_opt {
                if let Some(ptr) = incoming.any().downcast_ref::<DnsPointer>() {
                    if !self.subtype.contains_key(ptr.alias()) {
                        self.subtype
                            .insert(ptr.alias().to_string(), subtype.to_string());
                    }
                }
            }
        }

        // get the existing records for the type.
        let (table, key) = match incoming.get_type() {
            RRType::PTR => (&mut self.ptr, entry_name),
            RRType::SRV => (&mut self.srv, entry_name),
            RRType::TXT => (&mut self.txt, entry_name),
            RRType::A | RRType::AAAA => (&mut self.addr, entry_name.to_lowercase()),
            RRType::NSEC => (&mut self.nsec, entry_name.to_lowercase()),
            _ => return None,
        };
        let record_vec = if is_for_us {
            table.entry(key).or_default()
        } else {
            let known = table.get_mut(&key)?;
            if !known.iter().any(|r| r.matches(incoming.as_ref())) { return None; }
            known
        };

        if incoming.get_cache_flush() {
            let now = current_time_millis();
            let class = incoming.get_class();
            let rtype = incoming.get_type();

            record_vec.iter_mut().for_each(|r| {
                // When cache flush is asked, we set expire date to 1 second in the future if:
                // - The record has the same rclass
                // - The record was created more than 1 second ago.
                // - The record expire is more than 1 second away.
                // Ref: RFC 6762 Section 10.2
                //
                // Note: when the updated record actually expires, it will trigger events properly.
                let mut should_flush = false;

                if class == r.get_class()
                    && rtype == r.get_type()
                    && now > r.get_created() + 1000
                    && r.get_expire() > now + 1000
                {
                    should_flush = true;

                    // additional checks for address records.
                    if rtype == RRType::A || rtype == RRType::AAAA {
                        if let Some(addr) = r.any().downcast_ref::<DnsAddress>() {
                            if let Some(addr_b) = incoming.any().downcast_ref::<DnsAddress>() {
                                should_flush = valid_two_addrs_on_intf(
                                    &addr.address(),
                                    &addr_b.address(),
                                    intf,
                                );
                            }
                        }
                    }
                }

                if should_flush {
                    trace!("FLUSH one record: {:?}", &r);
                    let new_expire = now + 1000;
                    r.set_expire(new_expire);
                }
            });
        }

        // update TTL for existing record or create a new record.
        let (idx, updated) = match record_vec
            .iter_mut()
            .enumerate()
            .find(|(_idx, r)| r.matches(incoming.as_ref()))
        {
            Some((i, r)) => {
                // It is possible that this record was just updated in cache_flush
                // processing. That's okay. We can still reset here.
                r.reset_ttl(incoming.as_ref());
                (i, false)
            }
            None => {
                record_vec.insert(0, incoming); // A new record.
                (0, true)
            }
        };

        Some((record_vec.get(idx).unwrap(), updated))
    }

    /// Remove a record from the cache if exists, otherwise no-op
    pub(crate) fn remove(&mut self, record: &DnsRecordBox) -> bool {
        let mut found = false;
        let record_name = record.get_name();
        let record_vec = match record.get_type() {
            RRType::PTR => self.ptr.get_mut(record_name),
            RRType::SRV => self.srv.get_mut(record_name),
            RRType::TXT => self.txt.get_mut(record_name),
            RRType::A | RRType::AAAA => self.addr.get_mut(&record_name.to_lowercase()),
            RRType::NSEC => self.nsec.get_mut(&record_name.to_lowercase()),
            _ => return found,
        };
        if let Some(record_vec) = record_vec {
            record_vec.retain(|x| match x.matches(record.as_ref()) {
                true => {
                    found = true;
                    false
                }
                false => true,
            });
        }
        found
    }

    /// Iterates all ADDR records and remove ones that expired.
    /// Returns the expired ones in a map of names and addresses.
    pub(crate) fn evict_expired_addr(&mut self, now: u64) -> HashMap<String, HashSet<IpAddr>> {
        let mut removed = HashMap::new();

        self.addr.retain(|_, records| {
            records.retain(|addr| {
                let expired = addr.get_record().is_expired(now);
                if expired {
                    if let Some(addr_record) = addr.any().downcast_ref::<DnsAddress>() {
                        trace!("evict expired ADDR: {:?}", addr_record);
                        removed
                            .entry(addr.get_name().to_string())
                            .or_insert_with(HashSet::new)
                            .insert(addr_record.address());
                    }
                }
                !expired
            });

            !records.is_empty()
        });

        removed
    }

    /// Remove expired records independently. Report lost PTRs to browsers and
    /// re-resolve services whose SRV or TXT records changed.
    pub(crate) fn evict_expired_services(&mut self, now: u64, changed: &mut HashSet<String>) -> HashMap<String, HashSet<String>> {
        let mut expired_instances = HashMap::new();

        for table in [&mut self.srv, &mut self.txt] {
            table.retain(|name, records| {
                let previous = records.len();
                records.retain(|r| !r.get_record().is_expired(now));
                if records.len() != previous { changed.insert(name.clone()); }
                !records.is_empty()
            });
        }
        self.nsec.retain(|_, records| {
            records.retain(|r| !r.get_record().is_expired(now));
            !records.is_empty()
        });
        self.ptr.retain(|domain, records| {
            records.retain(|r| {
                let expired = r.get_record().is_expired(now);
                if let Some(ptr) = r.any().downcast_ref::<DnsPointer>() {
                    if expired {
                        expired_instances.entry(domain.clone()).or_insert_with(HashSet::new)
                            .insert(ptr.alias().to_string());
                    }
                }
                !expired
            });
            !records.is_empty()
        });
        let ptrs = &self.ptr;
        self.subtype.retain(|instance, domain| ptrs.get(domain).is_some_and(|records|
            records.iter().any(|r| r.any().downcast_ref::<DnsPointer>().is_some_and(|ptr| ptr.alias() == instance))
        ));

        expired_instances
    }

    /// Removes all records of a service type: PTR, SRV, TXT records and any ADDR records
    /// that are not referenced by any SRV record.
    pub(crate) fn remove_service_type(&mut self, ty_domain: &str) {
        let Some(ptr_records) = self.ptr.get_mut(ty_domain) else {
            return;
        };

        let mut hosts = HashSet::new();

        for ptr in ptr_records.iter() {
            if let Some(dns_ptr) = ptr.any().downcast_ref::<DnsPointer>() {
                let instance_name = dns_ptr.alias();

                // collect all hostnames from SRV records of this instance
                if let Some(srv_records) = self.srv.get_mut(instance_name) {
                    for srv in srv_records.iter() {
                        if let Some(dns_srv) = srv.any().downcast_ref::<DnsSrv>() {
                            hosts.insert(dns_srv.host().to_lowercase());
                        }
                    }
                }

                // remove all SRV records of this instance
                self.srv.remove(instance_name);

                // remove all TXT records of this instance
                self.txt.remove(instance_name);
            }
        }

        self.ptr.remove(ty_domain);

        // Check all hostnames in `hosts`: for each hostname, check if any SRV record
        // has `hostname` as its host. If no such SRV, remove the ADDR records of this hostname.
        for host in hosts {
            let mut has_srv = false;
            for srv_records in self.srv.values() {
                for srv in srv_records.iter() {
                    if let Some(dns_srv) = srv.any().downcast_ref::<DnsSrv>() {
                        if dns_srv.host().to_lowercase() == host {
                            has_srv = true;
                            break;
                        }
                    }
                }
                if has_srv {
                    break;
                }
            }

            if !has_srv {
                self.addr.remove(&host);
            }
        }
    }

    /// Checks refresh due for PTR records of `ty_domain`.
    /// Returns all updated refresh time.
    pub(crate) fn refresh_due_ptr(&mut self, ty_domain: &str) -> HashSet<u64> {
        let now = current_time_millis();

        // Check all PTR records for this ty_domain.
        self.ptr
            .get_mut(ty_domain)
            .into_iter()
            .flatten()
            .filter_map(|record| record.updated_refresh_time(now))
            .collect()
    }

    /// Returns a tuple of:
    /// 1. the map of instance names together with RRType(s) that are due for refresh
    ///     its SRV or TXT records.
    /// 2. the set of new timers that are due for refresh.
    pub(crate) fn refresh_due_srv_txt(
        &mut self,
        ty_domain: &str,
    ) -> (HashMap<String, Vec<RRType>>, HashSet<u64>) {
        let now = current_time_millis();

        let instances: Vec<_> = self
            .ptr
            .get(ty_domain)
            .into_iter()
            .flatten()
            .filter(|record| !record.get_record().is_expired(now))
            .filter_map(|record| {
                record
                    .any()
                    .downcast_ref::<DnsPointer>()
                    .map(|ptr| ptr.alias())
            })
            .collect();

        let mut refresh_due: HashMap<String, Vec<RRType>> = HashMap::new();
        let mut new_timers = HashSet::new();
        for instance in instances {
            // Check SRV records.
            let refresh_timers: HashSet<u64> = self
                .srv
                .get_mut(instance)
                .into_iter()
                .flatten()
                .filter_map(|record| record.updated_refresh_time(now))
                .collect();

            if !refresh_timers.is_empty() {
                refresh_due
                    .entry(instance.to_string())
                    .and_modify(|v| v.push(RRType::SRV))
                    .or_insert(vec![RRType::SRV]);
                new_timers.extend(refresh_timers);
            }

            // Check TXT records.
            let refresh_timers: HashSet<u64> = self
                .txt
                .get_mut(instance)
                .into_iter()
                .flatten()
                .filter_map(|record| record.updated_refresh_time(now))
                .collect();

            if !refresh_timers.is_empty() {
                refresh_due
                    .entry(instance.to_string())
                    .and_modify(|v| v.push(RRType::TXT))
                    .or_insert(vec![RRType::TXT]);
                new_timers.extend(refresh_timers);
            }
        }

        (refresh_due, new_timers)
    }

    /// Returns the set of `host`, where refreshing the A / AAAA records is due
    /// for a `ty_domain`.
    pub(crate) fn refresh_due_hosts(&mut self, ty_domain: &str) -> (HashSet<String>, HashSet<u64>) {
        let now = current_time_millis();

        let instances: Vec<_> = self
            .ptr
            .get(ty_domain)
            .into_iter()
            .flatten()
            .filter(|record| !record.get_record().is_expired(now))
            .filter_map(|record| {
                record
                    .any()
                    .downcast_ref::<DnsPointer>()
                    .map(|ptr| ptr.alias())
            })
            .collect();

        // Collect hostnames we have browsers for by SRV records.
        let mut hostnames_browsed = HashSet::new();
        for instance in instances {
            let hosts: HashSet<String> = self
                .srv
                .get(instance)
                .into_iter()
                .flatten()
                .filter_map(|record| {
                    record
                        .any()
                        .downcast_ref::<DnsSrv>()
                        .map(|srv| srv.host().to_string())
                })
                .collect();

            hostnames_browsed.extend(hosts);
        }
        let mut refresh_due = HashSet::new();
        let mut new_timers = HashSet::new();
        for hostname in hostnames_browsed {
            let refresh_timers: HashSet<u64> = self
                .addr
                .get_mut(&hostname)
                .into_iter()
                .flatten()
                .filter_map(|record| record.updated_refresh_time(now))
                .collect();

            if !refresh_timers.is_empty() {
                refresh_due.insert(hostname);
                new_timers.extend(refresh_timers);
            }
        }
        (refresh_due, new_timers)
    }

    /// Returns the set of A/AAAA records that are due for refresh for a `hostname`.
    ///
    /// For these records, their refresh time will be updated so that they will not refresh again.
    pub(crate) fn refresh_due_hostname_resolutions(
        &mut self,
        hostname: &str,
    ) -> HashSet<(String, IpAddr)> {
        let now = current_time_millis();

        self.addr
            .get_mut(hostname)
            .into_iter()
            .flatten()
            .filter_map(|record| {
                let rec = record.get_record_mut();
                if rec.is_expired(now) || !rec.refresh_due(now) {
                    return None;
                }
                rec.refresh_no_more();

                Some((
                    hostname.to_owned(),
                    record.any().downcast_ref::<DnsAddress>().unwrap().address(),
                ))
            })
            .collect()
    }

    /// Returns a list of Known Answer for a given question of `name` with `qtype`.
    /// The timestamp `now` is passed in to check TTL.
    ///
    /// Reference:  RFC 6762 section 7.1
    pub(crate) fn get_known_answers<'a>(
        &'a self,
        name: &str,
        qtype: RRType,
        now: u64,
    ) -> Vec<&'a DnsRecordBox> {
        let records_opt = match qtype {
            RRType::PTR => self.get_ptr(name),
            RRType::SRV => self.get_srv(name),
            RRType::A | RRType::AAAA => self.get_addr(name),
            RRType::TXT => self.get_txt(name),
            _ => None,
        };

        let records = match records_opt {
            Some(items) => items,
            None => return Vec::new(),
        };

        // From RFC 6762 section 7.1:
        // ..Generally, this applies only to Shared records, not Unique records,..
        //
        // ..a Multicast DNS querier SHOULD NOT include
        // records in the Known-Answer list whose remaining TTL is less than
        // half of their original TTL.
        records
            .iter()
            .filter(move |r| !r.get_record().is_unique() && !r.get_record().halflife_passed(now))
            .collect()
    }

    pub(crate) fn remove_addrs_on_disabled_intf(&mut self, disabled_intf: &Interface) {
        for (host, records) in self.addr.iter_mut() {
            records.retain(|record| {
                let Some(dns_addr) = record.any().downcast_ref::<DnsAddress>() else {
                    return false; // invalid address record.
                };

                // Remove the record if it is on this interface.
                if valid_ip_on_intf(&dns_addr.address(), disabled_intf) {
                    debug!(
                        "removing ADDR on disabled intf: {:?} host {host}",
                        dns_addr.address()
                    );
                    false
                } else {
                    true
                }
            });
        }
    }
}

/// Monotonic milliseconds for all record creation, refresh and expiry. Zero
/// is reserved for records written with their full TTL.
pub(crate) fn current_time_millis() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns_parser::{DnsRecordExt, DnsTxt, CLASS_IN};

    #[test]
    fn a_full_cache_keeps_what_it_holds_and_takes_no_new_instance_or_name() {
        use crate::dns_parser::DnsPointer;
        let intf = if_addrs::get_if_addrs().unwrap().into_iter().next().unwrap();
        let mut cache = DnsCache::new();
        let ty = "_raop._tcp.local.";
        let ptr = |i: usize| DnsPointer::new(ty, RRType::PTR, CLASS_IN, 4500, format!("room-{i}.{ty}")).boxed();
        let txt = |name: String| DnsTxt::new(&name, CLASS_IN, 4500, vec![0]).boxed();
        for i in 0..MAX_INSTANCES_PER_TYPE {
            assert!(cache.has_room_for(&ptr(i)));
            cache.add_or_update(&intf, ptr(i), true);
        }
        // One more instance of the type is refused; an instance it holds
        // is still renewed, and another type still has room.
        let late = ptr(MAX_INSTANCES_PER_TYPE);
        assert!(!cache.has_room_for(&late));
        assert!(cache.add_or_update(&intf, late, false).is_none());
        assert!(cache.add_or_update(&intf, ptr(0), false).is_some());
        assert_eq!(cache.ptr_count(), MAX_INSTANCES_PER_TYPE);
        assert!(cache.has_room_for(&DnsPointer::new("_airplay._tcp.local.", RRType::PTR, CLASS_IN, 4500, "a._airplay._tcp.local.".into()).boxed()));

        // Names: the cache as a whole takes no new name once it is full,
        // and a record under a name it holds still comes in.
        let mut i = 0;
        while cache.has_room_for(&txt(format!("name-{i}"))) {
            cache.add_or_update(&intf, txt(format!("name-{i}")), true);
            i += 1;
        }
        assert_eq!(cache.ptr.len() + cache.txt.len(), MAX_NAMES);
        assert!(cache.has_room_for(&DnsTxt::new("name-0", CLASS_IN, 4500, vec![1, b'a']).boxed()));

        // Records under one name.
        let mut cache = DnsCache::new();
        for n in 0..MAX_RECORDS_PER_NAME as u8 {
            let record = DnsTxt::new("one-name", CLASS_IN, 4500, vec![1, n]).boxed();
            assert!(cache.has_room_for(&record));
            cache.add_or_update(&intf, record, true);
        }
        assert!(!cache.has_room_for(&DnsTxt::new("one-name", CLASS_IN, 4500, vec![1, 200]).boxed()));
    }

    #[test]
    fn discovery_limits_cache_to_live_records_and_their_current_deadlines() {
        let intf = if_addrs::get_if_addrs().unwrap().into_iter().next().unwrap();
        let mut cache = DnsCache::new();
        let txt = |ttl| DnsTxt::new("room.local.", CLASS_IN, ttl, vec![0]).boxed();
        assert!(cache.add_or_update(&intf, txt(5), false).is_none());
        assert!(cache.txt.is_empty());
        for _ in 0..30 { cache.add_or_update(&intf, txt(1000), true); }
        cache.add_or_update(&intf, txt(1), true);
        assert_eq!(cache.txt_count(), 1);
        let expires = cache.txt["room.local."][0].get_expire();
        assert_eq!(cache.next_deadline(expires - 1), Some(expires));
        let mut changed = HashSet::new();
        cache.evict_expired_services(expires, &mut changed);
        assert!(changed.contains("room.local."));
        assert!(cache.txt.is_empty());
        assert_eq!(cache.next_deadline(expires), None);
    }
}
