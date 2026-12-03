//! Private Go adapter for the native TCP receipt coordinator, not a wire format.
use super::*;
use syntra_runtime::{
    elapsed::ElapsedDeadline,
    terminal::{
        Authority, MethodPolicy, MethodReceipts, Observation, OutcomeEvidence, OwnedWithdrawal,
        ScopedMethods, Transition,
    },
    ExecutionLease,
};

const MAX_METHODS: usize = 16;
pub(super) const MAX_CONFIG: usize = MAX_METHODS * (2 + 512 + 1 + 2 + 512 + 1 + 8 + 8 * (2 + 1024));
const MAX_FIELD: u32 = (1 << 29) - 1;
const MAX_WRAPPER_FIELDS: usize = 32;
const BUDGETED: u8 = 0x80;
pub(super) const MAX_TERMINAL_POLICY: usize = LIMIT * 2;
pub(in crate::production::managed::listener) const MAX_ACTIVE_POLICY: usize =
    MAX_POLICY + MAX_TERMINAL_POLICY;
const OBSERVE: &str = "terminal_observe";
const OUTCOME: &str = "terminal_outcome";
const COMMIT: &str = "terminal_commit";

pub(super) struct Settings {
    pub(super) methods: BTreeMap<String, MethodReceipts>,
    pub(super) scoped: ScopedMethods,
    pub(super) wrappers: BTreeMap<String, bool>,
    direct_budgets: BTreeMap<String, Duration>,
    wrapper_budgets: BTreeMap<String, Arc<WrapperBudget>>,
    read_timeout: Duration,
}

struct WrapperBudget {
    field: u32,
    caps: BTreeMap<String, Duration>,
}

/// Immutable answer needed to check the later, authorized classifier. It is
/// not a dispatch decision, and never extends the selected deadline.
pub(in crate::production) struct ScopedBudget {
    wrapper: Arc<WrapperBudget>,
    selected: Option<String>,
}

impl ScopedBudget {
    pub(in crate::production) fn allows(&self, operation: &str) -> bool {
        !self.wrapper.caps.contains_key(operation) || self.selected.as_deref() == Some(operation)
    }
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (prefix, rest) = data.split_at_checked(n)?;
    *data = rest;
    Some(prefix)
}

fn varint(data: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = data.split_first()?;
        *data = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

/// Timing-only projection: at most 32 top-level headers, no nested decoding,
/// allocations, or foreign calls. Duplicates and unsupported encodings give
/// no hint; a capped operation then cannot pass the scoped budget check.
fn wrapper_method(mut data: &[u8], method_field: u32) -> Option<&str> {
    let mut method = None;
    for _ in 0..MAX_WRAPPER_FIELDS {
        if data.is_empty() {
            break;
        }
        let key = u32::try_from(varint(&mut data)?).ok()?;
        let (field, wire) = (key >> 3, key & 7);
        if field == 0 {
            return None;
        }
        if field == method_field {
            if wire != 2 || method.is_some() {
                return None;
            }
            let n = usize::try_from(varint(&mut data)?).ok()?;
            if !(1..=512).contains(&n) {
                return None;
            }
            method = Some(std::str::from_utf8(take(&mut data, n)?).ok()?);
        } else {
            let n = match wire {
                0 => {
                    varint(&mut data)?;
                    continue;
                }
                1 => 8,
                2 => usize::try_from(varint(&mut data)?).ok()?,
                5 => 4,
                _ => return None,
            };
            take(&mut data, n)?;
        }
    }
    if data.is_empty() {
        method
    } else {
        None
    }
}

impl Settings {
    pub(super) fn parse(
        mut data: &[u8],
        read_ms: u32,
        routes: &Allowlist,
    ) -> AbiResult<Option<Self>> {
        if data.is_empty() && read_ms == 0 {
            return Ok(None);
        }
        if data.is_empty() || !(100..=250).contains(&read_ms) {
            return Err(INVALID);
        }
        fn field<'a>(data: &mut &'a [u8]) -> AbiResult<&'a [u8]> {
            let n = u16::from_be_bytes(
                take(data, 2)
                    .ok_or(INVALID)?
                    .try_into()
                    .map_err(|_| INVALID)?,
            );
            take(data, n.into()).ok_or(INVALID)
        }
        fn number(data: &mut &[u8]) -> AbiResult<u32> {
            Ok(u32::from_be_bytes(
                take(data, 4)
                    .ok_or(INVALID)?
                    .try_into()
                    .map_err(|_| INVALID)?,
            ))
        }
        let mut methods = BTreeMap::new();
        let mut scoped = ScopedMethods::new();
        let mut wrappers = BTreeMap::new();
        let mut direct_budgets = BTreeMap::new();
        let mut wrapper_budgets = BTreeMap::new();
        for index in 0.. {
            if data.is_empty() {
                break;
            }
            if index == MAX_METHODS {
                return Err(INVALID);
            }
            let first = std::str::from_utf8(field(&mut data)?).map_err(|_| INVALID)?;
            let (table, name, outer) = if !first.is_empty() {
                if !routes.0.contains(first) {
                    return Err(INVALID);
                }
                (&mut methods, first, None)
            } else {
                let outer = std::str::from_utf8(field(&mut data)?).map_err(|_| INVALID)?;
                let ordinary = match take(&mut data, 1).ok_or(INVALID)?[0] {
                    0 => false,
                    1 => true,
                    _ => return Err(INVALID),
                };
                if !routes.0.contains(outer)
                    || !MethodReceipts::Fixed(Vec::new())
                        .valid_for_method(outer, syntra_core::MAX_VERSION)
                    || wrappers
                        .insert(outer.to_owned(), ordinary)
                        .is_some_and(|old| old != ordinary)
                {
                    return Err(INVALID);
                }
                let name = std::str::from_utf8(field(&mut data)?).map_err(|_| INVALID)?;
                (
                    scoped.entry(outer.to_owned()).or_default(),
                    name,
                    Some(outer),
                )
            };
            let flags = take(&mut data, 1).ok_or(INVALID)?[0];
            let count = flags & !BUDGETED;
            if flags & BUDGETED != 0 {
                let ms = number(&mut data)?;
                if !(1..=120_000).contains(&ms) {
                    return Err(INVALID);
                }
                let budget = Duration::from_millis(ms.into());
                if let Some(outer) = outer {
                    let field = number(&mut data)?;
                    if !(1..=MAX_FIELD).contains(&field) {
                        return Err(INVALID);
                    }
                    let wrapper =
                        wrapper_budgets
                            .entry(outer.to_owned())
                            .or_insert_with(|| WrapperBudget {
                                field,
                                caps: BTreeMap::new(),
                            });
                    if wrapper.field != field {
                        return Err(INVALID);
                    }
                    wrapper.caps.insert(name.to_owned(), budget);
                } else {
                    direct_budgets.insert(name.to_owned(), budget);
                }
            }
            let receipts = match count {
                0 => MethodReceipts::Fixed(field(&mut data)?.to_vec()),
                1..=8 => MethodReceipts::Outcomes(
                    (0..count)
                        .map(|_| field(&mut data).map(<[u8]>::to_vec))
                        .collect::<AbiResult<_>>()?,
                ),
                _ => return Err(INVALID),
            };
            if !receipts.valid_for_method(name, syntra_core::MAX_VERSION)
                || table.insert(name.to_owned(), receipts).is_some()
            {
                return Err(INVALID);
            }
        }
        if wrappers.keys().any(|name| methods.contains_key(name)) {
            return Err(INVALID);
        }
        Ok(Some(Self {
            methods,
            scoped,
            wrappers,
            direct_budgets,
            wrapper_budgets: wrapper_budgets
                .into_iter()
                .map(|(outer, budget)| (outer, Arc::new(budget)))
                .collect(),
            read_timeout: Duration::from_millis(read_ms.into()),
        }))
    }

    pub(super) fn request_budget(&self, method: &str, payload: &[u8]) -> Option<Duration> {
        self.direct_budgets.get(method).copied().or_else(|| {
            let wrapper = self.wrapper_budgets.get(method)?;
            wrapper
                .caps
                .get(wrapper_method(payload, wrapper.field)?)
                .copied()
        })
    }

    pub(super) fn scoped_budget(&self, method: &str, payload: &[u8]) -> Option<ScopedBudget> {
        let wrapper = self.wrapper_budgets.get(method)?;
        let selected = wrapper_method(payload, wrapper.field)
            .filter(|name| wrapper.caps.contains_key(*name))
            .map(str::to_owned);
        Some(ScopedBudget {
            wrapper: wrapper.clone(),
            selected,
        })
    }

    pub(super) fn policy(&self, binding: Arc<Binding>) -> MethodPolicy {
        MethodPolicy {
            methods: self.methods.clone(),
            authority: Arc::new(Adapter(binding)),
            read_timeout: self.read_timeout,
        }
    }
}

struct Adapter(Arc<Binding>);

type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl Adapter {
    async fn request(
        &self,
        stage: &'static str,
        claim: Option<&Transition>,
        deadline: ElapsedDeadline,
        lease: Option<ExecutionLease>,
    ) -> PolicyResult {
        let mut input = Zeroizing::new(Vec::new());
        if let Some(claim) = claim {
            input.extend_from_slice(claim.reservation.as_bytes());
            input.extend_from_slice(&claim.expected_revision.to_be_bytes());
            let outer = claim.outer_method.as_deref().unwrap_or_default();
            for name in [claim.method.as_str(), outer] {
                input.extend_from_slice(&(name.len() as u16).to_be_bytes());
                input.extend_from_slice(name.as_bytes());
            }
            if stage == COMMIT {
                if let Some(payload) = claim.outer_payload() {
                    input.extend_from_slice(payload);
                }
            }
        }
        self.0.run_policy(stage, input, deadline, true, lease).await
    }
}

fn classify(data: &[u8], claim: Option<&Transition>, selected: bool) -> Option<OutcomeEvidence> {
    let (kind, id, revision, expected, owner) = (
        *data.first()?,
        *data.get(1)?,
        u64::from_be_bytes(data.get(2..10)?.try_into().ok()?),
        u64::from_be_bytes(data.get(10..18)?.try_into().ok()?),
        <&[u8; 32]>::try_from(data.get(18..)?).ok()?,
    );
    if kind == 1 && id == 0 && revision != 0 && expected == 0 && *owner == [0; 32] {
        return Some(OutcomeEvidence::Binding(Observation::Active { revision }));
    }
    if kind == 5 && id == 0 && revision == 0 && expected == 0 && *owner == [0; 32] {
        return Some(OutcomeEvidence::Binding(Observation::HardDenied));
    }
    let claim = claim?;
    if owner != claim.reservation.as_bytes()
        || expected != claim.expected_revision
        || revision <= expected
    {
        return None;
    }
    let reservation = claim.reservation.clone();
    let withdrawal = OwnedWithdrawal {
        reservation: reservation.clone(),
        expected_revision: expected,
        revision,
    };
    match (kind, id, selected) {
        (2, 0, false) => Some(OutcomeEvidence::Binding(Observation::OwnedCommitted {
            reservation,
            expected_revision: expected,
            revision,
        })),
        (3, 0, true) => Some(OutcomeEvidence::OwnedPending(withdrawal)),
        (4, 1..=8, true) => Some(OutcomeEvidence::OwnedOutcome {
            withdrawal,
            outcome_id: id,
        }),
        _ => None,
    }
}

impl Authority for Adapter {
    fn locally_valid(&self) -> bool {
        !self.0.stopped()
    }

    fn observe(&self, _: Option<Transition>) -> Work<'_, Observation> {
        Box::pin(std::future::ready(Observation::Unknown)) // Never invent a fresh budget.
    }

    fn observe_with_budget(
        &self,
        claim: Option<Transition>,
        budget: ElapsedDeadline,
    ) -> Work<'_, Observation> {
        Box::pin(async move {
            let Ok(data) = self.request(OBSERVE, claim.as_ref(), budget, None).await else {
                return Observation::Unknown;
            };
            match classify(&data, claim.as_ref(), false) {
                Some(OutcomeEvidence::Binding(observation)) => observation,
                _ => Observation::Unknown,
            }
        })
    }

    fn observe_outcome_with_budget(
        &self,
        claim: Transition,
        budget: ElapsedDeadline,
    ) -> Work<'_, OutcomeEvidence> {
        Box::pin(async move {
            match self.request(OUTCOME, Some(&claim), budget, None).await {
                Ok(data) => classify(&data, Some(&claim), true),
                Err(_) => None,
            }
            .unwrap_or(OutcomeEvidence::Binding(Observation::Unknown))
        })
    }

    fn commit(&self, _: Transition, _: ExecutionLease) -> Work<'_, ()> {
        Box::pin(std::future::ready(())) // Only the deadline-aware entry may mutate.
    }

    fn commit_with_budget(
        &self,
        claim: Transition,
        lease: ExecutionLease,
        budget: ElapsedDeadline,
    ) -> Work<'_, ()> {
        Box::pin(async move {
            let _ = self
                .request(COMMIT, Some(&claim), budget, Some(lease))
                .await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(path: &str, choices: u8, payloads: &[&[u8]]) -> Vec<u8> {
        let mut bytes = (path.len() as u16).to_be_bytes().to_vec();
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(choices);
        for payload in payloads {
            bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            bytes.extend_from_slice(payload);
        }
        bytes
    }

    #[test]
    fn opt_in_budget_selects_exact_direct_and_scoped_methods() {
        let direct = "/fixture.Service/Retire";
        let outer = "/fixture.Router/Invoke";
        let inner = "/fixture.Operation/Retire";
        let allowed = Allowlist([direct.to_owned(), outer.to_owned()].into());
        let mut spec = table(direct, BUDGETED, &[]);
        spec.extend(3000u32.to_be_bytes());
        spec.extend([0, 0]); // Empty fixed receipt.
        spec.extend([0, 0]); // Scoped entry marker.
        spec.extend((outer.len() as u16).to_be_bytes());
        spec.extend(outer.as_bytes());
        spec.push(1);
        spec.extend(table(inner, BUDGETED, &[]));
        spec.extend(1250u32.to_be_bytes());
        let field_offset = spec.len();
        spec.extend(2u32.to_be_bytes());
        spec.extend([0, 0]);
        let settings = Settings::parse(&spec, 200, &allowed).unwrap().unwrap();
        assert_eq!(
            settings.request_budget(direct, b"opaque"),
            Some(Duration::from_secs(3))
        );
        let mut payload = vec![10, 1, 0, 18, inner.len() as u8];
        payload.extend(inner.as_bytes());
        assert_eq!(
            settings.request_budget(outer, &payload),
            Some(Duration::from_millis(1250))
        );
        assert!(settings
            .scoped_budget(outer, &payload)
            .unwrap()
            .allows(inner));
        assert_eq!(settings.request_budget(inner, &payload), None);
        for ambiguous in [
            [&payload[..], &[18, 1, b'?']].concat(),
            [&payload[..], &[26, 4]].concat(), // Truncated field.
            [&payload[..], &[24, 0].repeat(MAX_WRAPPER_FIELDS)].concat(),
            [vec![10, (payload.len() - 3) as u8], payload[3..].to_vec()].concat(),
            vec![18, 1, b'?'],
        ] {
            assert_eq!(settings.request_budget(outer, &ambiguous), None);
            let check = settings.scoped_budget(outer, &ambiguous).unwrap();
            assert!(!check.allows(inner));
            assert!(check.allows("/fixture.Operation/Other"));
        }
        spec[field_offset + 3] = 0;
        assert!(Settings::parse(&spec, 200, &allowed).is_err());
    }

    #[test]
    fn provider_terminal_policy_refuses_bad_configuration_at_bind() {
        let path = "/fixture.Service/Retire";
        let allowed = Allowlist([path.to_owned()].into());
        let fixed = table(path, 0, &[b"ok"]);
        let selected = table(path, 2, &[b"", b"chosen"]);
        for complete in [&fixed, &selected] {
            assert!(Settings::parse(complete, 200, &allowed).is_ok());
            assert!(Settings::parse(complete, 99, &allowed).is_err());
            assert!(Settings::parse(&complete[..complete.len() - 1], 200, &allowed).is_err());
        }
        let oversized_candidate = table(path, 2, &[b"ok", &[0; 1024]]);
        assert!(Settings::parse(&oversized_candidate, 200, &allowed).is_err());
        let unknown_path = table("/fixture.Service/Other", 0, &[b""]);
        assert!(Settings::parse(&unknown_path, 200, &allowed).is_err());
        assert!(Settings::parse(&[fixed, selected].concat(), 200, &allowed).is_err());
    }

    #[test]
    fn provider_terminal_ordinary_evidence_requires_actual_active_revision() {
        let mut evidence = [0; 50];
        evidence[0] = 1;
        assert!(classify(&evidence, None, false).is_none());
        evidence[9] = 7;
        assert!(matches!(
            classify(&evidence, None, false),
            Some(OutcomeEvidence::Binding(Observation::Active {
                revision: 7
            }))
        ));
        evidence[0] = 2;
        assert!(classify(&evidence, None, false).is_none());
    }

    #[test]
    fn provider_terminal_wrapper_table_does_not_create_a_direct_operation() {
        let outer = "/fixture.Router/Invoke";
        let inner = "/fixture.Operation/Retire";
        let allowed = Allowlist([outer.to_owned()].into());
        let mut spec = vec![0, 0];
        spec.extend_from_slice(&(outer.len() as u16).to_be_bytes());
        spec.extend_from_slice(outer.as_bytes());
        spec.push(1);
        spec.extend(table(inner, 0, &[b"receipt"]));
        let settings = Settings::parse(&spec, 200, &allowed).unwrap().unwrap();
        assert!(settings.methods.is_empty());
        assert!(settings.scoped[outer].contains_key(inner));
        assert_eq!(settings.wrappers.get(outer), Some(&true));
        assert!(Settings::parse(&[spec.clone(), spec.clone()].concat(), 200, &allowed).is_err());
        assert!(Settings::parse(&[spec, table(outer, 0, &[b""])].concat(), 200, &allowed).is_err());
    }
}
