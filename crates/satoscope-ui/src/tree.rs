//! The money tree of a transaction: what the transactions on the ways into and
//! out of it move, and which of them make long straight chains.

use std::collections::{HashMap, HashSet};

use crate::coins::At;
use crate::load::Spend;

/// A transaction of a tree. Amounts are in satoshis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    pub at: At,
    /// What it spends, none for a coinbase.
    pub spent: u64,
    /// What it pays, `OP_RETURN` excluded.
    pub out: u64,
    /// What of `out` nothing has spent.
    pub unspent: u64,
    /// How many of the coins it spends the tree leaves out at its limit.
    pub more_back: u32,
    /// How many of its coins that are spent the tree leaves out at its limit.
    pub more_on: u32,
}

/// The money tree of a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// The transaction it grows from.
    pub at: At,
    /// That one first, then the others, nearest first.
    pub nodes: Vec<Node>,
    /// What one of them spends of another, on the ways into and out of `at`.
    pub coins: Vec<Spend>,
    /// How many transactions next to those of `nodes` the tree left out at
    /// its limit. There may be more past them.
    pub beyond: u32,
    /// Whose coins each of `nodes` spends: the one that made a coin, the one
    /// that spends it and the id of its address.
    pub spends: Vec<(At, At, u32)>,
    /// Whom each of `nodes` pays, by the ids of the addresses.
    pub pays: Vec<(At, u32)>,
}

/// Where the money of one address goes through a tree.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Way {
    /// The transactions that pay it or spend what it has.
    pub txs: HashSet<At>,
    /// Its coins, by the one that made them and the one that spends them.
    pub coins: HashSet<(At, At)>,
}

impl Tree {
    /// The way of the address `id` through the tree.
    #[must_use]
    pub fn way(&self, id: u32) -> Way {
        let mut way = Way::default();
        for &(tx, _) in self.pays.iter().filter(|pay| pay.1 == id) {
            way.txs.insert(tx);
        }
        for &(maker, spender, _) in self.spends.iter().filter(|spend| spend.2 == id) {
            way.txs.insert(spender);
            way.coins.insert((maker, spender));
        }

        way
    }
}

/// A straight chain of a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fold {
    /// Its transactions, in the order the money goes.
    pub txs: Vec<At>,
    /// What they pay beside the coins that carry the chain on, in satoshis.
    pub paid_out: u64,
}

/// The chains of `tree` with at least `least` transactions, by where they
/// start.
///
/// A transaction is in a chain if it takes all it spends from one transaction
/// of the tree, one transaction of the tree spends from it, and the tree
/// leaves none of its coins out. The one the tree grows from is in none.
#[must_use]
pub fn folds(tree: &Tree, least: usize) -> Vec<Fold> {
    // For each transaction, how many coins it has on a side, and one of them.
    let mut into: HashMap<At, (u32, Spend)> = HashMap::new();
    let mut from: HashMap<At, (u32, Spend)> = HashMap::new();
    for &coin in &tree.coins {
        into.entry(coin.spender).or_insert((0, coin)).0 += 1;
        from.entry(coin.maker).or_insert((0, coin)).0 += 1;
    }
    // Each link of a chain: what it pays beside the chain, and the next one.
    let links: HashMap<At, (u64, At)> = tree
        .nodes
        .iter()
        .filter(|node| node.at != tree.at && node.more_back == 0 && node.more_on == 0)
        .filter_map(|node| {
            let &(1, back) = into.get(&node.at)? else {
                return None;
            };
            let &(1, on) = from.get(&node.at)? else {
                return None;
            };
            (back.amount == node.spent)
                .then(|| (node.at, (node.out.saturating_sub(on.amount), on.spender)))
        })
        .collect();

    let mut firsts: Vec<At> = links
        .keys()
        .copied()
        .filter(|at| !links.contains_key(&into[at].1.maker))
        .collect();
    firsts.sort_unstable();
    firsts
        .into_iter()
        .map(|first| {
            let mut fold = Fold {
                txs: Vec::new(),
                paid_out: 0,
            };
            let mut at = first;
            while let Some(&(paid, next)) = links.get(&at) {
                fold.txs.push(at);
                fold.paid_out = fold.paid_out.saturating_add(paid);
                at = next;
            }

            fold
        })
        .filter(|fold| fold.txs.len() >= least)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coin(from: u32, to: u32, amount: u64) -> Spend {
        Spend {
            maker: (0, from),
            spender: (0, to),
            amount,
        }
    }

    /// A tree from 0 with these coins, where each transaction but 0 spends
    /// what the tree brings it and pays it all on.
    fn tree(coins: &[Spend]) -> Tree {
        let mut txs: Vec<u32> = coins
            .iter()
            .flat_map(|coin| [coin.maker.1, coin.spender.1])
            .collect();
        txs.sort_unstable();
        txs.dedup();
        let nodes = txs
            .into_iter()
            .map(|tx| {
                let spent = coins
                    .iter()
                    .filter(|coin| coin.spender.1 == tx)
                    .map(|coin| coin.amount)
                    .sum();
                Node {
                    at: (0, tx),
                    spent,
                    out: spent,
                    unspent: 0,
                    more_back: 0,
                    more_on: 0,
                }
            })
            .collect();

        Tree {
            at: (0, 0),
            nodes,
            coins: coins.to_vec(),
            beyond: 0,
            spends: Vec::new(),
            pays: Vec::new(),
        }
    }

    #[test]
    fn the_way_of_an_address_is_its_coins_and_who_pays_or_spends_it() {
        let mut tree = tree(&[coin(0, 1, 5), coin(1, 2, 5), coin(1, 3, 5)]);
        // 0 pays address 7, 1 spends it and 2 pays it again. 3 spends 8.
        tree.spends = vec![((0, 0), (0, 1), 7), ((0, 1), (0, 3), 8)];
        tree.pays = vec![((0, 0), 7), ((0, 2), 7), ((0, 3), 9)];

        let way = tree.way(7);

        assert_eq!(way.txs, HashSet::from([(0, 0), (0, 1), (0, 2)]));
        assert_eq!(way.coins, HashSet::from([((0, 0), (0, 1))]));
    }

    fn fold(txs: &[u32], paid_out: u64) -> Fold {
        Fold {
            txs: txs.iter().map(|&tx| (0, tx)).collect(),
            paid_out,
        }
    }

    /// 0 pays 1, which pays 2, which pays 3, which pays 4 and 5.
    fn chain() -> Tree {
        tree(&[
            coin(0, 1, 100),
            coin(1, 2, 97),
            coin(2, 3, 95),
            coin(3, 4, 60),
            coin(3, 5, 30),
        ])
    }

    #[test]
    fn a_straight_chain_folds_and_says_what_it_paid_out() {
        // 3 has two ways on, so the chain ends before it. 1 paid out 3, 2
        // paid out 2.
        let tree = chain();

        assert_eq!(folds(&tree, 2), [fold(&[1, 2], 5)]);
        assert_eq!(folds(&tree, 3), []);
    }

    #[test]
    fn a_chain_stops_where_money_joins_or_coins_are_left_out() {
        let mut joined = chain();
        // 2 spends money from outside the tree as well.
        joined.nodes[2].spent += 1;
        assert_eq!(folds(&joined, 1), [fold(&[1], 3)]);

        let mut cut = chain();
        cut.nodes[1].more_on = 4;
        assert_eq!(folds(&cut, 1), [fold(&[2], 2)]);
    }

    #[test]
    fn the_transaction_the_tree_grows_from_is_in_no_chain() {
        let mut tree = chain();
        tree.at = (0, 2);

        assert_eq!(folds(&tree, 1), [fold(&[1], 3)]);
    }
}
