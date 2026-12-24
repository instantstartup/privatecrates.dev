//! What an organisation pays a month for its member count, and how that price is billed on Stripe.

/// The price of each member past the free limit, per month: the Stripe price (`scripts/stripe-setup.sh`).
pub const MEMBER_PRICE_USD: u64 = 10;
/// The price in steps, each up to that many members, that price a month. Up to the first step's members the price
/// ramps by [`MEMBER_PRICE_USD`] a member and stops at the first step's price.
pub const PRICE_STEPS: [(u64, u64); 2] = [(50, 100), (200, 250)];
/// The most an organisation pays a month, however many members it has: the price past the last step.
pub const PRICE_CAP_USD: u64 = 500;

/// The monthly price in US dollars for an organisation with `members` members: free up to `free_member_limit`,
/// then [`MEMBER_PRICE_USD`] for each member past it up to the first step, then the steps, then [`PRICE_CAP_USD`].
pub fn monthly_price_usd(members: u64, free_member_limit: u64) -> u64 {
    if members <= free_member_limit {
        return 0;
    }
    match PRICE_STEPS.iter().position(|&(up_to, _)| members <= up_to) {
        Some(0) => (members - free_member_limit)
            .saturating_mul(MEMBER_PRICE_USD)
            .min(PRICE_STEPS[0].1),
        Some(step) => PRICE_STEPS[step].1,
        None => PRICE_CAP_USD,
    }
}

/// The subscription's quantity for a monthly price: the Stripe price is one [`MEMBER_PRICE_USD`] unit, so the
/// quantity is the price in those units.
pub fn stripe_quantity(price_usd: u64) -> u64 {
    price_usd / MEMBER_PRICE_USD
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_price_at_each_edge() {
        // Members, the price a month, and the quantity Stripe bills it as.
        for (members, price, quantity) in [
            (0, 0, 0),
            (5, 0, 0),
            (6, 10, 1),
            (15, 100, 10),
            (16, 100, 10),
            (50, 100, 10),
            (51, 250, 25),
            (200, 250, 25),
            (201, 500, 50),
            (100_000, 500, 50),
        ] {
            assert_eq!(monthly_price_usd(members, 5), price, "{members} members");
            assert_eq!(stripe_quantity(price), quantity, "{members} members");
        }
    }

    #[test]
    fn the_price_never_falls_as_an_organisation_grows_and_never_passes_the_cap() {
        for members in 0..=1000 {
            let price = monthly_price_usd(members, 5);
            let next = monthly_price_usd(members + 1, 5);
            assert!(price <= next, "{members} members: {price}, then {next}");
            assert!(next <= PRICE_CAP_USD, "{} members: {next}", members + 1);
            assert_eq!(price % MEMBER_PRICE_USD, 0, "{members} members: {price}");
        }
    }
}
