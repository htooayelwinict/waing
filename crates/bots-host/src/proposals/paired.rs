//! Owner-only handoff between two authenticated installations. A missing
//! answer leaves the source reservation intact. Lookup never starts a create.
use super::*;

/// The pairing service supplies the endpoint. Each call must check the
/// authenticated installation against the reservation before delivery.
pub trait OfferPeer: Send + Sync {
    fn installation(&self) -> Result<String>;
    fn create(&self,r:&Reservation,details:&RemoteCreate<'_>)->Result<OfferReceipt>;
    fn lookup(&self,r:&Reservation)->Result<Option<OfferReceipt>>;
    fn abandon(&self,r:&Reservation)->Result<OfferReceipt>;
}

impl OfferPeer for Host {
    fn installation(&self)->Result<String> { self.installation_id() }
    fn create(&self,r:&Reservation,details:&RemoteCreate<'_>)->Result<OfferReceipt> {
        self.create_offered(&Audience::Owner,r,details)
    }
    fn lookup(&self,r:&Reservation)->Result<Option<OfferReceipt>> {
        self.lookup_offered(&Audience::Owner,r)
    }
    fn abandon(&self,r:&Reservation)->Result<OfferReceipt> {
        self.abandon_offered(&Audience::Owner,r)
    }
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Review {
    pub proposer:String,
    pub offer:String,
    pub source:String,
    pub destination:String,
    pub card:OfferView,
    pub pending:Option<Reservation>,
}

impl Host {
    pub fn review_paired_offer(&self,who:&Audience,bot:&str,offer:&str,peer:&dyn OfferPeer)
        ->Result<Review> {
        owner(who)?;
        let destination=peer.installation()?;
        let source=self.installation_id()?;
        if destination==source || !url_safe_id(&destination,128) {
            return Err(fault("offer_other_host"));
        }
        let card=self.offer(who,bot,offer)?;
        let pending=self.offer_reservation(who,bot,offer)?;
        if card.reserved_for.as_deref()!=pending.as_ref().map(|r|r.destination.as_str()) ||
            pending.as_ref().is_some_and(|r| r.destination!=destination || r.source!=source) {
            return Err(fault("offer_reserved"));
        }
        Ok(Review { proposer:bot.into(),offer:offer.into(),source,destination,card,pending })
    }

    /// Accept exactly the reviewed plain proposal. Templates and custom
    /// artwork need the separate reviewed archive flow.
    pub fn confirm_paired_offer(&self,who:&Audience,review:&Review,peer:&dyn OfferPeer)
        ->Result<Option<OfferReceipt>> {
        owner(who)?;
        if self.review_paired_offer(who,&review.proposer,&review.offer,peer)? != *review {
            return Err(fault("proposal_changed"));
        }
        if let Some(reservation)=&review.pending {
            return self.reconcile_paired_offer(who,reservation,peer,false);
        }
        let card=&review.card;
        if card.template.is_some() || card.mascot.is_some() { return Err(fault("package_required")); }
        let details=RemoteCreate { name:&card.name,agent:&card.agent,purpose:&card.purpose };
        let reservation=self.reserve_reviewed_offer(who,&review.proposer,&review.offer,
            &review.destination,&details,crate::imports::now_ms(),Some(&card.digest))?;
        if peer.installation()?!=reservation.destination { return Err(fault("offer_other_host")); }
        let receipt=peer.create(&reservation,&details)?;
        self.accept_peer_answer(who,&reservation,peer,receipt)
    }

    /// Only an explicit owner abandon may retire a pending destination.
    /// A lost response never releases the source card for creation elsewhere.
    pub fn reconcile_paired_offer(&self,who:&Audience,reservation:&Reservation,
        peer:&dyn OfferPeer,abandon:bool)->Result<Option<OfferReceipt>> {
        owner(who)?;
        if self.offer_reservation(who,&reservation.proposer,&reservation.offer)?.as_ref()!=Some(reservation)
            || peer.installation()?!=reservation.destination || self.installation_id()?!=reservation.source {
            return Err(fault("offer_receipt_mismatch"));
        }
        let answer=if abandon { Some(peer.abandon(reservation)?) } else { peer.lookup(reservation)? };
        match answer {
            Some(receipt)=>self.accept_peer_answer(who,reservation,peer,receipt),
            None=>Ok(None),
        }
    }

    fn accept_peer_answer(&self,who:&Audience,r:&Reservation,peer:&dyn OfferPeer,
        receipt:OfferReceipt)->Result<Option<OfferReceipt>> {
        if &receipt.reservation!=r || peer.installation()?!=r.destination {
            return Err(fault("offer_receipt_mismatch"));
        }
        self.settle_offer(who,&receipt)
    }
}
