use crate::caps::{CapsPattern, CapsSet, Constraint, Domain, FieldMask, SetField, TensorPattern};

pub(crate) fn tensor_in_domain(domain: Domain) -> CapsPattern {
    CapsPattern::Tensor(TensorPattern {
        domain: SetField::one(domain),
        ..TensorPattern::default()
    })
}

pub(crate) fn domain_transfer(from: Domain, to: Domain) -> Constraint {
    Constraint::Derived {
        input: CapsSet::one(tensor_in_domain(from)),
        passthrough: FieldMask::ALL,
        output: tensor_in_domain(to),
    }
}

pub(crate) fn demands_domain(target: &CapsPattern, domain: Domain) -> bool {
    matches!(target, CapsPattern::Tensor(t) if matches!(&t.domain, SetField::OneOf(d) if d.contains(&domain)))
}
