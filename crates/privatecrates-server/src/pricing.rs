//! What an organisation pays a month for its member count, and how that price is billed on Stripe.

/// The price of each member past the free limit, per month: the Stripe price (`scripts/stripe-setup.sh`).
pub const MEMBER_PRICE_USD: u64 = 10;
/// The most an organisation pays a month, however many members it has.
pub const PRICE_CAP_USD: u64 = 100;

/// The monthly price in US dollars for an organisation with `members` members: free up to `free_member_limit`.
pub fn monthly_price_usd(members: u64, free_member_limit: u64) -> u64 {
    members
        .saturating_sub(free_member_limit)
        .saturating_mul(MEMBER_PRICE_USD)
        .min(PRICE_CAP_USD)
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
    fn the_price_ramps_to_its_cap() {
        let price = |members| monthly_price_usd(members, 5);
        assert_eq!(
            [0, 5, 6, 10, 15, 16, 500].map(price),
            [0, 0, 10, 50, 100, 100, 100]
        );
    }
}
