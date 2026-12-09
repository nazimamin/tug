//! The registration of a launch of `tug claude`, which hands out its token,
//! and the record of its end, as jobs of the queue.

use tug_domain::{Command, RuleId, apply, prepare};

use super::Job;
use crate::core::Core;
use crate::error::Error;
use crate::event::Event;
use crate::launch::{Exit, Launch, LaunchId, LaunchToken, NewLaunch, Registered};
use crate::save::Save;

/// How many IDs a launch is given before its registration fails, when the
/// store has a launch of each already.
const MINT_TRIES: usize = 3;

impl Core {
    /// Registers a launch of `tug claude` and hands out its token, this once.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownProfile`] when `new.profile` names an unconfigured
    /// profile, [`Error::Domain`] when `new.rule` is invalid or conflicts with
    /// an active reservation or cordoned account, [`Error::Random`] when no
    /// token can be made, [`Error::NotSaved`] when the store did not save the
    /// launch or its rule, and [`Error::Stopping`] when the core is stopping.
    pub async fn register_launch(&self, new: NewLaunch) -> Result<Registered, Error> {
        self.queued(|answer| Job::Register { new, answer }).await
    }

    /// Records the end of a launch's client. Its token is not known after.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownLaunch`] when no launch that has not ended has the ID,
    /// [`Error::NotSaved`] when the store did not save the end, and
    /// [`Error::Stopping`] when the core is stopping.
    pub async fn end_launch(&self, launch: LaunchId, exit: Exit) -> Result<(), Error> {
        self.queued(|answer| Job::End {
            launch,
            exit,
            answer,
        })
        .await
    }

    /// Registers a launch under a new ID. A launch the store refuses because it
    /// has a launch of that ID already, as one minted again after the clock was
    /// set back, gets another, [`MINT_TRIES`] times at most. The caller hears
    /// of the launch stored.
    pub(super) async fn register(&self, new: NewLaunch) -> Result<Registered, Error> {
        let token = LaunchToken::mint()?;
        let mut tries = 1;
        let (launch, cmd) = loop {
            let (launch, cmd, rule_records) = self.prepare_launch(&new, &token)?;
            let kept = launch.clone();
            let sent = token.clone();
            match self
                .save_interactive(|done, gate| Save::Launch {
                    launch: kept,
                    token: sent,
                    records: rule_records,
                    done,
                    gate: Some(gate),
                })
                .await
            {
                Ok(()) => break (launch, cmd),
                Err(not) if not.is_id_taken() && tries < MINT_TRIES => tries += 1,
                Err(not) => return Err(Error::NotSaved(not)),
            }
        };
        let id = launch.id;
        self.with(|state, changed, now| {
            state.launches.add(launch);
            if let Ok(changes) = apply(&mut state.pool, &cmd, now) {
                changed.absorb(changes);
            }
            changed.event(Event::LaunchRegistered { launch: id });
        });
        Ok(Registered { launch: id, token })
    }

    fn prepare_launch(
        &self,
        new: &NewLaunch,
        token: &LaunchToken,
    ) -> Result<(Launch, Command, Vec<tug_domain::Record>), Error> {
        self.with(|state, _, now| {
            if let Some(profile) = &new.profile
                && state.file.config().profile(profile).is_none()
            {
                return Err(Error::UnknownProfile(profile.clone()));
            }
            let launch_id = LaunchId::from(state.mint(now));
            let rule = match &new.rule {
                Some(spec) => {
                    let rule_id = RuleId::try_from(format!("r-{}", state.mint(now)).as_str())?;
                    Some(spec.clone().into_rule(rule_id, launch_id, now))
                }
                None => None,
            };
            let rule_id = rule.as_ref().map(|r| r.id.clone());
            let cmd = Command::LaunchStarted {
                launch: launch_id,
                profile: new.profile.clone(),
                rule,
                at: now,
            };
            let records = prepare(&state.pool, &cmd)?;
            let launch = Launch {
                id: launch_id,
                token_hash: token.hash(),
                started_at: now,
                body: new.body(rule_id.as_ref()),
            };
            Ok((launch, cmd, records))
        })
    }

    pub(super) async fn end(&self, launch: LaunchId, exit: Exit) -> Result<(), Error> {
        let (at, cmd, records) = self.with(|state, _, now| {
            if !state.launches.has(launch) {
                return Err(Error::UnknownLaunch(launch));
            }
            let cmd = Command::LaunchEnded { launch, at: now };
            let records = prepare(&state.pool, &cmd)?;
            Ok::<_, Error>((now, cmd, records))
        })?;
        self.save_interactive(|done, gate| Save::LaunchEnded {
            launch,
            at,
            records,
            done,
            gate: Some(gate),
        })
        .await?;
        self.with(|state, changed, now| {
            state.launches.end(launch);
            if let Ok(changes) = apply(&mut state.pool, &cmd, now) {
                changed.absorb(changes);
            }
            changed.event(Event::LaunchEnded { launch, exit });
        });
        Ok(())
    }
}
